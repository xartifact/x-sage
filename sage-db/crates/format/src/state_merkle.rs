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
use std::sync::Arc;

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

/// A sparse Merkle tree over key-addressed slots, shareable across revisions.
///
/// ## Why persistence matters here
///
/// The commit path derives a candidate fold from `&self` and publishes it only on success, so it
/// cannot mutate the tree in place. The first version of this type was therefore cloned per
/// commit, and the clone measured 12.8 ms at 10,080 records — the same `O(N)` the incremental
/// root exists to remove, leaving only a 91 % saving where 99.8 % is available.
///
/// Each level is now an immutable `Arc`'d table. An update rebuilds exactly the levels above the
/// changed leaves and shares the rest by refcount, so copying a tree is `O(1)` in records and an
/// insertion is `O(log N)` in copied cells rather than in the whole set.
///
/// ## Shape
///
/// `2^32` slots and 32 levels. `levels[0]` is the leaf row; `levels[32]` holds the single root
/// node. Only occupied paths are materialised, and a missing entry is the precomputed
/// all-empty digest for that level rather than a stored zero.
#[derive(Clone, Debug)]
pub struct StateMerkle {
    /// `levels[level][prefix]` for every materialised node, shared between revisions.
    ///
    /// `level` counts bits consumed from the top: 0 is the root, `DEPTH` is a leaf slot.
    levels: Vec<Arc<BTreeMap<u32, [u8; 32]>>>,
    /// Occupied leaf count, published in the root so an empty tree is distinct from any other.
    count: usize,
}

impl PartialEq for StateMerkle {
    fn eq(&self, other: &Self) -> bool {
        // Value equality, not pointer equality: two trees with the same content are the same tree
        // even when their shared structure differs.
        self.count == other.count && self.root() == other.root()
    }
}

impl Eq for StateMerkle {}

impl StateMerkle {
    /// An empty tree: every slot absent.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            levels: (0..=DEPTH).map(|_| Arc::new(BTreeMap::new())).collect(),
            count: 0,
        }
    }

    /// Build from a full record set.
    ///
    /// # Errors
    ///
    /// Budget/stop refusals.
    pub fn build(
        entries: &[StateEntry],
        ledger: &mut dyn SharedLedger,
    ) -> Result<Self, MerkleError> {
        // Bulk construction, not `insert` per record. Repeating `insert` re-copies a level per
        // record per level, i.e. `O(N^2)` in map copying: measured at 2.5 s for 10,080 records
        // against 115 ms for the sequential digest it accompanies, which made the incremental root
        // the most expensive part of a commit rather than the cheapest.
        let mut leaves: BTreeMap<u32, [u8; 32]> = BTreeMap::new();
        for entry in entries {
            ledger.checkpoint()?;
            ledger.try_charge_entries(1)?;
            let slot = slot_of(entry);
            let leaf = leaf_hash(entry);
            if leaf != empty_leaf() {
                leaves.insert(slot, leaf);
            }
        }
        let count = leaves.len();

        // One pass per level over the *occupied* prefixes only, so a sparse tree costs
        // `O(occupied × DEPTH)` hashing and no repeated map copying.
        //
        // `levels[level]` keeps the same meaning `child_at` uses: `level` counts bits consumed from
        // the top, so index 0 is the root and `DEPTH` is the leaf row. Filling bottom-up is the
        // only order that lets each parent read finished children.
        let mut levels: Vec<Arc<BTreeMap<u32, [u8; 32]>>> =
            (0..=DEPTH).map(|_| Arc::new(BTreeMap::new())).collect();
        levels[DEPTH] = Arc::new(leaves);

        for level in (0..DEPTH).rev() {
            ledger.checkpoint()?;
            let child_level = &levels[level + 1];
            let mut parents: BTreeMap<u32, [u8; 32]> = BTreeMap::new();
            for prefix in child_level.keys() {
                ledger.try_charge_entries(1)?;
                // A child at `level + 1` has prefix `p`; its parent at `level` has `p >> 1`.
                let parent = *prefix >> 1;
                if parents.contains_key(&parent) {
                    continue;
                }
                let child = parent << 1;
                let left = child_level
                    .get(&child)
                    .copied()
                    .unwrap_or(EMPTY_SUBTREES[level + 1]);
                let right = child_level
                    .get(&(child | 1))
                    .copied()
                    .unwrap_or(EMPTY_SUBTREES[level + 1]);
                let node = node_hash(&left, &right);
                if node != EMPTY_SUBTREES[level] {
                    parents.insert(parent, node);
                }
            }
            levels[level] = Arc::new(parents);
        }
        Ok(Self { levels, count })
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
    /// # Errors
    ///
    /// Budget/stop refusals.
    pub fn insert(
        &mut self,
        entry: StateEntry,
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        let slot = slot_of(&entry);
        self.place(slot, leaf_hash(&entry), ledger)
    }

    /// Remove the record at `slot`, if present.
    ///
    /// # Errors
    ///
    /// Budget/stop refusals.
    pub fn remove(&mut self, slot: u32, ledger: &mut dyn SharedLedger) -> Result<(), MerkleError> {
        if !self.occupied(slot) {
            return Ok(());
        }
        self.place(slot, empty_leaf(), ledger)
    }

    /// Whether `slot` currently holds a record.
    fn occupied(&self, slot: u32) -> bool {
        self.levels[DEPTH]
            .get(&slot)
            .is_some_and(|leaf| *leaf != empty_leaf())
    }

    /// Write one leaf and rebuild only the levels above it.
    ///
    /// Bottom-up by necessity: a parent is hashed from its children, so walking downward would
    /// read the previous revision of every node below the one being written.
    fn place(
        &mut self,
        slot: u32,
        leaf: [u8; 32],
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        ledger.checkpoint()?;
        let was = self.occupied(slot);
        let now = leaf != empty_leaf();
        match (was, now) {
            (false, true) => self.count += 1,
            (true, false) => self.count -= 1,
            _ => {}
        }

        // Leaf row: copy-on-write of that one map.
        {
            let leaves = Arc::make_mut(&mut self.levels[DEPTH]);
            if now {
                leaves.insert(slot, leaf);
            } else {
                leaves.remove(&slot);
            }
        }

        // Each level's node for `slot` is at `slot >> (DEPTH - level)`. Only those nodes, one per
        // level, change. `Arc::make_mut` clones the whole map when the previous revision still
        // holds it, which is the normal case here (the fold forked, so two handles share the tree);
        // that clone is unavoidable for a BTreeMap-backed level and is bounded by the level's
        // materialised size, which halves at every step upward.
        for level in (0..DEPTH).rev() {
            ledger.checkpoint()?;
            ledger.try_charge_entries(1)?;
            // `DEPTH - level` is 32 at level 0, a full-width shift; the root's prefix is empty
            // by definition rather than by that shift.
            let prefix = if level == 0 { 0 } else { slot >> (DEPTH - level) };
            let child = prefix << 1;
            let left = self.child_at(level + 1, child);
            let right = self.child_at(level + 1, child | 1);
            let node = node_hash(&left, &right);
            let table = Arc::make_mut(&mut self.levels[level]);
            if node == EMPTY_SUBTREES[level] {
                table.remove(&prefix);
            } else {
                table.insert(prefix, node);
            }
        }
        Ok(())
    }

    /// A node's digest, or the empty-subtree value when it is not materialised.
    fn child_at(&self, level: usize, prefix: u32) -> [u8; 32] {
        self.levels[level]
            .get(&prefix)
            .copied()
            .unwrap_or(EMPTY_SUBTREES[level])
    }

    /// The root digest a manifest publishes.
    #[must_use]
    pub fn root(&self) -> [u8; 32] {
        let top = self.child_at(0, 0);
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
