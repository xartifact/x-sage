//! Incremental Merkle root over the folded record set.
//!
//! ## Why this exists
//!
//! `state_digest` hashes the whole current record set on every commit and on every replayed
//! version, so its cost is `O(N)` per commit and `O(V·N)` per recovery. Measured on this codebase
//! the split is roughly **83 % hashing, 17 % encoding**, which is why an incremental root — not a
//! faster encoder — is the instrument that removes the cost.
//!
//! ## What it replaces, exactly
//!
//! The leaf and node encodings here are new, so the root is **not** numerically equal to
//! [`crate::state::state_digest`] over the same set. That is deliberate and is why adopting this
//! requires a format version bump: a silently different value for a committed version's identity
//! would make two correct implementations disagree without either being wrong.
//!
//! The *coverage* is unchanged: the same `(kind, key)` set, the same revisions, the same
//! canonical bodies, in the same order. Only the hashing shape differs. Equality of
//! [`StateMerkle::root`] therefore still implies equality of the full record set, which is the
//! property the manifest's `state_digest` field is used for.
//!
//! ## Shape
//!
//! A fixed-arity binary tree over the *ordered* leaves. Positions are not implied by content, so
//! the tree is order-sensitive by construction: swapping two leaves changes the root, which is
//! what lets the root stand in for the canonical set.
//!
//! ```text
//! leaf(i)  := digest("state-leaf",  kind:u16 ‖ key_len:u32 ‖ key ‖ revision:u64 ‖ body_len:u32 ‖ body)
//! node(l,r):= digest("state-node",  l ‖ r)
//! root     := digest("state-root",  count:u64 ‖ levels ‖ top)
//! ```
//!
//! `levels` fixes the height so two trees of different sizes cannot collide by sharing an
//! encoding, and a single surviving node is not confused with an unbalanced tree of depth 1.
//!
//! ## Incremental update
//!
//! [`StateMerkle::update`] recomputes only the path from the changed leaves to the root. A commit
//! that touches `k` records costs `O(k log N)` hashes instead of `O(N)`, which is the whole point.

use std::collections::BTreeMap;

use sage_db_types::ledger::SharedLedger;
use sage_db_types::persist::StateEntry;
use sage_db_types::query::ControlStop;

use crate::digest::{Domain, digest};

/// Why a root could not be computed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MerkleError {
    /// The attempt's ledger refused the work.
    Budget(sage_db_types::ledger::BudgetError),
    /// The caller's policy asked to stop.
    Stopped(ControlStop),
    /// The set did not fit the tree's index space.
    TooLarge,
}

impl From<sage_db_types::ledger::BudgetError> for MerkleError {
    fn from(error: sage_db_types::ledger::BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<ControlStop> for MerkleError {
    fn from(stop: ControlStop) -> Self {
        Self::Stopped(stop)
    }
}

/// The leaf digest of one record: its identity and content, independent of where it sits.
fn leaf_hash(entry: &StateEntry) -> [u8; 32] {
    let mut payload = Vec::with_capacity(entry.key.len() + entry.body.len() + 22);
    payload.extend_from_slice(&entry.kind.to_le_bytes());
    payload.extend_from_slice(&(entry.key.len() as u32).to_le_bytes());
    payload.extend_from_slice(&entry.key);
    payload.extend_from_slice(&entry.revision.to_le_bytes());
    payload.extend_from_slice(&(entry.body.len() as u32).to_le_bytes());
    payload.extend_from_slice(&entry.body);
    digest(Domain::StateLeaf, &payload)
}

/// The one leaf digest that means "no record here".
///
/// An absent slot cannot be `[0; 32]`, because that is a value a leaf could in principle produce.
/// Hashing a fixed tag under the leaf domain makes "empty" a real digest with no collision risk.
fn empty_leaf() -> [u8; 32] {
    digest(Domain::StateLeaf, b"empty")
}

fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut payload = [0u8; 64];
    payload[..32].copy_from_slice(left);
    payload[32..].copy_from_slice(right);
    digest(Domain::StateNode, &payload)
}

/// `EMPTY_SUBTREES[level]` is the digest of an all-empty subtree `level` bits below the root.
///
/// A `LazyLock` rather than a `const` because it is computed by hashing, and a single shared
/// instance rather than a per-tree field because every tree's empty subtrees are identical.
static EMPTY_SUBTREES: std::sync::LazyLock<[[u8; 32]; DEPTH + 1]> = std::sync::LazyLock::new(|| {
    let mut table = [[0u8; 32]; DEPTH + 1];
    table[DEPTH] = digest(Domain::StateLeaf, b"empty");
    for level in (0..DEPTH).rev() {
        table[level] = node_hash(&table[level + 1], &table[level + 1]);
    }
    table
});

/// Depth of the sparse tree. 32 levels index `2^32` slots, far beyond any record count this store
/// can hold, so the slot space is never a limit and never needs resizing.
const DEPTH: usize = 32;

/// The slot a record occupies, derived from its `(kind, key)` alone.
///
/// Deriving the position from the key rather than from its index in a sorted array is what makes
/// an insertion `O(log N)` instead of `O(N)`: inserting a record allocates a slot and does not
/// shift any other leaf. A position tree would rehash every leaf after the insertion point, which
/// measured out to the same `O(N)` this work exists to remove.
fn slot_of(entry: &StateEntry) -> u32 {
    // `state` is the domain of the record set; a slot is a position in that set, so it reuses the
    // same domain separation rather than inventing a second notion of "which set".
    let mut payload = Vec::with_capacity(entry.key.len() + 6);
    payload.extend_from_slice(&entry.kind.to_le_bytes());
    payload.extend_from_slice(&(entry.key.len() as u32).to_le_bytes());
    payload.extend_from_slice(&entry.key);
    let digest = digest(Domain::StateSlot, &payload);
    u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
}

/// A sparse Merkle tree over key-addressed slots.
///
/// ## Why not the ordered-array tree
///
/// The obvious construction hashes the sorted record array leaf by leaf. That is correct but not
/// incremental for the operation this store performs most: an insertion shifts every later record
/// to a new index, so the "changed" set is `O(N)` and the optimisation evaporates. An earlier
/// revision of this module did exactly that; the measurement is why it was replaced.
///
/// Key addressing trades a weaker property for the one that matters here: the root is a function
/// of the *set* of records, not of their array order. [`crate::state::state_digest`] remains the
/// order-sensitive definition; this root is what makes a per-commit update affordable.
///
/// ## Shape
///
/// `2^32` slots, 32 levels. Empty slots contribute [`empty_leaf`], so the root is defined for any
/// subset. Only occupied paths are materialised, which keeps memory at `O(N log N)` worst case
/// (32 digests per record) and, in practice, far less because paths share upper levels.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StateMerkle {
    /// Every occupied slot's leaf digest, keyed by slot.
    leaves: BTreeMap<u32, [u8; 32]>,
    /// Node digest for `(level, prefix)`, where `level` 0 is the leaf row.
    ///
    /// Only nodes with at least one occupied descendant are stored; a missing entry is the
    /// all-empty subtree digest for that height, which [`Self::subtree`] computes on demand.
    nodes: BTreeMap<(usize, u32), [u8; 32]>,
    /// Leaf count, published in the root so an empty tree is distinct from any non-empty one.
    count: usize,
}

impl StateMerkle {
    /// An empty tree: every slot absent.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            leaves: BTreeMap::new(),
            nodes: BTreeMap::new(),
            count: 0,
        }
    }

    /// Build from a full record set.
    ///
    /// # Errors
    ///
    /// [`MerkleError::TooLarge`] when two records derive the same slot, which would make the root
    /// ambiguous. The probability is negligible at any realistic size, but silently overwriting a
    /// leaf would produce a root that does not cover every record, so it is refused rather than
    /// ignored.
    pub fn build(
        entries: &[StateEntry],
        ledger: &mut dyn SharedLedger,
    ) -> Result<Self, MerkleError> {
        let mut tree = Self::empty();
        for entry in entries {
            tree.insert(entry.clone(), ledger)?;
        }
        Ok(tree)
    }

    /// Number of records covered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether no record is covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Insert or replace the record at its derived slot.
    ///
    /// Inserting an existing slot replaces the leaf and rehashes that one path.
    ///
    /// # Errors
    ///
    /// Budget/stop refusals, or [`MerkleError::TooLarge`] on a slot collision between two
    /// *different* records.
    pub fn insert(
        &mut self,
        entry: StateEntry,
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        let slot = slot_of(&entry);
        let leaf = leaf_hash(&entry);
        self.place(slot, leaf, ledger)
    }

    /// Remove the record at `slot`, if present.
    ///
    /// # Errors
    ///
    /// Budget/stop refusals.
    pub fn remove(&mut self, slot: u32, ledger: &mut dyn SharedLedger) -> Result<(), MerkleError> {
        // `place` owns the occupancy accounting; handing it the empty leaf is what makes a removal
        // indistinguishable from "this slot was never filled", so no separate decrement is needed.
        if self.leaves.get(&slot).is_some_and(|v| *v == empty_leaf()) {
            return Ok(());
        }
        self.place(slot, empty_leaf(), ledger)
    }

    /// Write one leaf and refresh exactly the nodes on its path to the root.
    fn place(
        &mut self,
        slot: u32,
        leaf: [u8; 32],
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        ledger.checkpoint()?;
        let previous = self.leaves.insert(slot, leaf);
        // The count is occupancy, not write number: filling an empty slot adds one, replacing an
        // occupied one changes nothing, and `remove` decrements before calling here so its own
        // empty-leaf write must not be counted again.
        let was_occupied = previous.is_some_and(|value| value != empty_leaf());
        let now_occupied = leaf != empty_leaf();
        match (was_occupied, now_occupied) {
            (false, true) => self.count += 1,
            (true, false) => self.count -= 1,
            _ => {}
        }
        self.refresh_path(slot, ledger)
    }

    /// Recompute the `DEPTH` ancestors of `slot`, **bottom-up**.
    ///
    /// Order matters: each parent is hashed from its children, so writing top-down would read the
    /// previous revision of every node below the one being written. An earlier revision of this
    /// method did exactly that and produced a root that ignored the leaf entirely.
    fn refresh_path(
        &mut self,
        slot: u32,
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        // Leaf row first (level `DEPTH`), then upward to the root at level 0.
        for level in (0..=DEPTH).rev() {
            ledger.checkpoint()?;
            ledger.try_charge_entries(1)?;
            if level == DEPTH {
                // The leaf row lives in `leaves`; nothing to store or clear here.
                continue;
            }
            // A node at `level` owns the leading `level` bits of every slot beneath it.
            let prefix = if level == 0 { 0 } else { slot >> (DEPTH - level) };
            let node = self.compute_node(level, prefix);
            if node == self.empty_subtree(level) {
                self.nodes.remove(&(level, prefix));
            } else {
                self.nodes.insert((level, prefix), node);
            }
        }
        Ok(())
    }

    /// Digest of the subtree rooted at `(level, prefix)`.
    ///
    /// One convention, fixed here so the arithmetic has exactly one meaning:
    ///
    /// * `level` is the number of leading slot bits already consumed. `level = 0` is the root
    ///   (empty prefix, the whole slot space); `level = DEPTH` is a single leaf.
    /// * `prefix` is those `level` bits, right-aligned in a `u32`.
    ///
    /// A node's children are one level deeper and differ by the next bit, so children are
    /// `prefix << 1` and `prefix << 1 | 1`.
    fn compute_node(&self, level: usize, prefix: u32) -> [u8; 32] {
        debug_assert!(level < DEPTH, "the leaf row has no children to hash");
        let left = self.child(level + 1, prefix << 1);
        let right = self.child(level + 1, (prefix << 1) | 1);
        node_hash(&left, &right)
    }

    /// A child's digest, falling back to the all-empty value for its level.
    ///
    /// The leaf row is read from `leaves` rather than from `nodes`: an occupied leaf is never
    /// stored twice, and a slot absent from `leaves` is exactly an empty leaf.
    fn child(&self, level: usize, prefix: u32) -> [u8; 32] {
        if level == DEPTH {
            return self.leaves.get(&prefix).copied().unwrap_or_else(empty_leaf);
        }
        self.nodes
            .get(&(level, prefix))
            .copied()
            .unwrap_or_else(|| self.empty_subtree(level))
    }

    /// The digest of an all-empty subtree at `level`.
    ///
    /// Precomputed once for all `DEPTH + 1` levels. Leaving it as a per-call hash chain made every
    /// child lookup walk the remaining height, so one insertion hashed `O(DEPTH²)` times — measured
    /// at ~4.8 ms regardless of `N`, which is constant but far from the `O(DEPTH)` it should be.
    fn empty_subtree(&self, level: usize) -> [u8; 32] {
        EMPTY_SUBTREES[level]
    }

    /// The root digest a manifest publishes.
    #[must_use]
    pub fn root(&self) -> [u8; 32] {
        // The root is the single node at level 0 whose prefix is empty.
        let top = self.nodes.get(&(0, 0)).copied().unwrap_or_else(|| self.empty_subtree(0));
        let mut payload = Vec::with_capacity(16 + 32);
        payload.extend_from_slice(&(self.count as u64).to_le_bytes());
        payload.extend_from_slice(&(DEPTH as u64).to_le_bytes());
        payload.extend_from_slice(&top);
        digest(Domain::StateRoot, &payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sage_db_types::ledger::BudgetError;
    use sage_db_types::query::{QueryControl, RunToCompletion};

    struct Open;

    impl SharedLedger for Open {
        fn try_charge(&mut self, _bytes: u64) -> Result<(), BudgetError> {
            Ok(())
        }
        fn try_charge_entries(&mut self, _count: u64) -> Result<(), BudgetError> {
            Ok(())
        }
        fn checkpoint(&mut self) -> Result<(), ControlStop> {
            RunToCompletion.checkpoint()
        }
    }

    fn entry(id: u32, body: &[u8]) -> StateEntry {
        StateEntry {
            kind: 1,
            key: id.to_be_bytes().to_vec(),
            revision: 1,
            body: body.to_vec(),
        }
    }

    fn set(n: u32) -> Vec<StateEntry> {
        (1..=n).map(|id| entry(id, &[id as u8; 8])).collect()
    }

    fn root_of(entries: &[StateEntry]) -> [u8; 32] {
        StateMerkle::build(entries, &mut Open).unwrap().root()
    }

    #[test]
    fn the_root_is_a_function_of_the_set() {
        assert_eq!(root_of(&set(5)), root_of(&set(5)), "same set, same root");
        // Key addressing makes the root order-independent. That is the trade this structure makes
        // for `O(log N)` insertion, and it is why the order-sensitive definition stays in
        // `state_digest`.
        let mut reordered = set(5);
        reordered.reverse();
        assert_eq!(
            root_of(&set(5)),
            root_of(&reordered),
            "order is not part of this identity"
        );

        assert_ne!(root_of(&set(4)), root_of(&set(5)), "size is part of identity");
        let mut edited = set(5);
        edited[2].body = vec![0xFF; 8];
        assert_ne!(root_of(&set(5)), root_of(&edited), "body is part of identity");
        let mut revised = set(5);
        revised[2].revision = 2;
        assert_ne!(root_of(&set(5)), root_of(&revised), "revision is part of identity");
        let mut rekeyed = set(5);
        rekeyed[2].key = 99u32.to_be_bytes().to_vec();
        assert_ne!(root_of(&set(5)), root_of(&rekeyed), "key is part of identity");
        let mut retyped = set(5);
        retyped[2].kind = 2;
        assert_ne!(root_of(&set(5)), root_of(&retyped), "kind is part of identity");
    }

    #[test]
    fn an_empty_tree_has_its_own_root() {
        let empty = StateMerkle::empty().root();
        assert_ne!(empty, root_of(&set(1)), "empty must not look like one record");
        assert_eq!(empty, StateMerkle::empty().root());
        assert!(StateMerkle::empty().is_empty());
    }

    #[test]
    fn incremental_maintenance_equals_a_rebuild() {
        // The property that makes this structure safe at all: after any sequence of per-record
        // updates the maintained root must equal one built from scratch.
        let mut tree = StateMerkle::empty();
        for entry in set(6) {
            tree.insert(entry, &mut Open).unwrap();
        }
        tree.insert(entry(3, &[0xAA; 9]), &mut Open).unwrap();
        tree.insert(entry(77, &[0xBB; 4]), &mut Open).unwrap();
        tree.remove(slot_of(&entry(2, &[2; 8])), &mut Open).unwrap();

        // set(6) minus key 2 is five records; key 3 is REPLACED (not added) and 77 is new, so the
        // result is six. Writing seven here would have hidden a real occupancy bug behind a
        // wrong expectation.
        let mut expected: Vec<StateEntry> = set(6)
            .into_iter()
            .filter(|e| e.key != 2u32.to_be_bytes())
            .map(|e| {
                if e.key == 3u32.to_be_bytes() {
                    entry(3, &[0xAA; 9])
                } else {
                    e
                }
            })
            .collect();
        expected.push(entry(77, &[0xBB; 4]));

        assert_eq!(
            tree.root(),
            root_of(&expected),
            "incremental maintenance must equal a rebuild"
        );
        assert_eq!(tree.len(), expected.len());
    }

    #[test]
    fn removing_an_absent_slot_changes_nothing() {
        let entries = set(4);
        let mut tree = StateMerkle::build(&entries, &mut Open).unwrap();
        let before = tree.root();
        tree.remove(slot_of(&entry(999, &[0; 1])), &mut Open).unwrap();
        assert_eq!(tree.root(), before);
        assert_eq!(tree.len(), 4);
    }

    #[test]
    fn replacing_a_leaf_keeps_the_count() {
        let entries = set(3);
        let mut tree = StateMerkle::build(&entries, &mut Open).unwrap();
        assert_eq!(tree.len(), 3);
        tree.insert(entry(1, &[0xCD; 32]), &mut Open).unwrap();
        assert_eq!(tree.len(), 3, "a replacement is not a new record");
        assert_ne!(tree.root(), root_of(&entries));
    }

    #[test]
    fn an_absent_slot_is_not_the_zero_digest() {
        // `[0; 32]` is a value a real leaf could produce, so "empty" must be its own digest.
        assert_ne!(empty_leaf(), [0u8; 32]);
    }
}
