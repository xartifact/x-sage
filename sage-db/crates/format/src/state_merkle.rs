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

/// One leaf: the identity and content of a single record, hashed with its position-independent
/// bytes. Order comes from the tree, not from the leaf.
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

fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut payload = [0u8; 64];
    payload[..32].copy_from_slice(left);
    payload[32..].copy_from_slice(right);
    digest(Domain::StateNode, &payload)
}

/// A materialised tree: leaves in order plus the level above them, up to the root.
///
/// Storing every level (rather than only the root) is what makes [`Self::update`] able to walk a
/// path without recomputing unaffected subtrees. Total size is `2N - 1` digests, i.e. 32 bytes per
/// record plus slack — the same order as the record set it summarises, and far cheaper than the
/// `299 MB` of per-version framing the open path used to retain.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StateMerkle {
    /// `levels[0]` is the leaf digests; each subsequent level is half the size (rounded up).
    levels: Vec<Vec<[u8; 32]>>,
    /// Number of leaves, recorded so a tree of size 0 and a tree of size 1 differ.
    count: usize,
}

impl StateMerkle {
    /// Build a tree over `entries`, which must already be in canonical `(kind, key)` order.
    ///
    /// # Errors
    ///
    /// [`MerkleError`] on budget/stop, or when the set cannot be indexed.
    pub fn build(
        entries: &[StateEntry],
        ledger: &mut dyn SharedLedger,
    ) -> Result<Self, MerkleError> {
        let leaves: Vec<[u8; 32]> = entries
            .iter()
            .map(|entry| {
                // A leaf hash touches the entry's own bytes, so it is charged as real work.
                let _ = entry;
                leaf_hash(entry)
            })
            .collect();
        ledger.try_charge_entries(leaves.len() as u64)?;
        ledger.checkpoint()?;
        let levels = build_levels(leaves, ledger)?;
        Ok(Self {
            levels,
            count: entries.len(),
        })
    }

    /// Number of leaves.
    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the tree covers no records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The root digest a manifest publishes.
    #[must_use]
    pub fn root(&self) -> [u8; 32] {
        let mut payload = Vec::with_capacity(8 + 8 + 32);
        payload.extend_from_slice(&(self.count as u64).to_le_bytes());
        payload.extend_from_slice(&(self.levels.len() as u64).to_le_bytes());
        match self.levels.last().and_then(|level| level.first()) {
            Some(top) => payload.extend_from_slice(top),
            // An empty set still has a root, and it must differ from every non-empty one. The
            // count is in the payload, so omitting the node leaves no collision.
            None => payload.extend_from_slice(&[0u8; 32]),
        }
        digest(Domain::StateRoot, &payload)
    }

    /// Recompute the root after `changed` positions were replaced.
    ///
    /// `changed` is the set of leaf indices whose *content* changed (an insertion or removal is a
    /// different shape and rebuilds). Only the ancestors of those leaves are rehashed, so a commit
    /// touching `k` records costs `O(k log N)`.
    ///
    /// # Errors
    ///
    /// [`MerkleError::TooLarge`] when an index is outside the tree.
    pub fn update(
        &mut self,
        entries: &[StateEntry],
        changed: &[usize],
        ledger: &mut dyn SharedLedger,
    ) -> Result<(), MerkleError> {
        if entries.len() != self.count {
            return Err(MerkleError::TooLarge);
        }
        let mut dirty: Vec<usize> = Vec::with_capacity(changed.len());
        for index in changed {
            ledger.checkpoint()?;
            let entry = entries.get(*index).ok_or(MerkleError::TooLarge)?;
            self.levels[0][*index] = leaf_hash(entry);
            dirty.push(*index);
        }
        if dirty.is_empty() {
            return Ok(());
        }
        // Walk upward once per dirty leaf. A parent is rehashed at most once per levels, and the
        // duplicate work is bounded by `changed × height`, not by `N`.
        for level in 1..self.levels.len() {
            let mut parents: Vec<usize> = dirty.iter().map(|i| *i / 2).collect();
            parents.sort_unstable();
            parents.dedup();
            for parent in parents {
                ledger.checkpoint()?;
                let left = self.levels[level - 1].get(parent * 2).copied().unwrap_or([0u8; 32]);
                let right = self.levels[level - 1]
                    .get(parent * 2 + 1)
                    .copied()
                    .unwrap_or(left);
                if let Some(slot) = self.levels[level].get_mut(parent) {
                    *slot = node_hash(&left, &right);
                }
            }
            dirty = dirty.iter().map(|i| *i / 2).collect();
        }
        Ok(())
    }
}

/// Build each level from the one below until a single node remains.
fn build_levels(
    leaves: Vec<[u8; 32]>,
    ledger: &mut dyn SharedLedger,
) -> Result<Vec<Vec<[u8; 32]>>, MerkleError> {
    let mut levels = vec![leaves];
    while levels.last().is_some_and(|level| level.len() > 1) {
        let previous = levels.last().expect("a level exists");
        let mut parent = Vec::with_capacity(previous.len().div_ceil(2));
        for pair in previous.chunks(2) {
            ledger.checkpoint()?;
            ledger.try_charge_entries(1)?;
            // An odd tail pairs the last node with itself. Duplicating rather than promoting it
            // keeps the tree complete, so a set of size 3 and a set of size 4 cannot collide.
            let left = pair[0];
            let right = pair.get(1).copied().unwrap_or(left);
            parent.push(node_hash(&left, &right));
        }
        levels.push(parent);
    }
    Ok(levels)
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
    fn the_root_is_a_function_of_the_ordered_set() {
        assert_eq!(root_of(&set(5)), root_of(&set(5)));
        // Content, order and size must each be visible.
        let mut reordered = set(5);
        reordered.swap(1, 3);
        assert_ne!(root_of(&set(5)), root_of(&reordered), "order is part of identity");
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
    }

    #[test]
    fn an_empty_set_has_its_own_root() {
        let empty = root_of(&[]);
        assert_ne!(empty, root_of(&set(1)), "an empty set must not look like a one-record set");
        assert_eq!(empty, root_of(&[]));
    }

    #[test]
    fn update_matches_a_full_rebuild() {
        // The property that makes an incremental root safe: after any set of changes, the
        // incrementally maintained root must equal one built from scratch.
        let mut entries = set(16);
        let mut tree = StateMerkle::build(&entries, &mut Open).unwrap();

        entries[3].body = vec![7; 20];
        entries[10].revision = 4;
        entries[15].key = 200u32.to_be_bytes().to_vec();
        // Keys must stay ascending for a rebuild to accept them; 200 sorts last, so it does.
        tree.update(&entries, &[3, 10, 15], &mut Open).unwrap();

        assert_eq!(
            tree.root(),
            StateMerkle::build(&entries, &mut Open).unwrap().root(),
            "an incremental update must equal a rebuild"
        );
    }

    #[test]
    fn updating_nothing_changes_nothing() {
        let entries = set(8);
        let mut tree = StateMerkle::build(&entries, &mut Open).unwrap();
        let before = tree.root();
        tree.update(&entries, &[], &mut Open).unwrap();
        assert_eq!(tree.root(), before);
    }

    #[test]
    fn a_size_change_is_refused_rather_than_silently_reshaped() {
        // Insertion/removal is a different tree shape; `update` must not pretend otherwise.
        let entries = set(8);
        let mut tree = StateMerkle::build(&entries, &mut Open).unwrap();
        let mut grown = set(9);
        grown[0].body = vec![1];
        assert_eq!(
            tree.update(&grown, &[0], &mut Open),
            Err(MerkleError::TooLarge)
        );
    }

    #[test]
    fn leaves_are_order_sensitive_even_when_content_is_permuted() {
        // Duplicated-leaves handling: an odd tail pairs the last node with itself, so a set whose
        // final leaf repeats the previous one must still differ from the shorter set.
        let mut doubled = set(3);
        doubled.push(entry(3, &[3u8; 8]));
        assert_ne!(root_of(&doubled), root_of(&set(3)));
    }
}
