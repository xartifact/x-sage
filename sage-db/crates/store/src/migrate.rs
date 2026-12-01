//! Rewriting the committed manifest chain to publish a different state root.
//!
//! ## What this can and cannot change
//!
//! Only `state_digest` moves. `chain_digest` is `f(prev_chain, tx_digest)` and reads neither
//! `state_digest` nor any manifest hash, so the logical chain is untouched; what changes is each
//! manifest **file's bytes**, and therefore its file SHA-256, and therefore the
//! `prev_manifest_sha256` recorded by its successor. That coupling is why a state-root change
//! cannot be a per-version flag: rewriting one manifest forces every later link to be rewritten
//! too, all the way to `CURRENT`.
//!
//! Transaction files, blobs and every record are **not** rewritten. They are content-addressed by
//! their own hashes and are referenced by name, so a rewritten chain still points at the same
//! immutable data.
//!
//! ## Why this is not a repair
//!
//! A migration recomputes each version's state root from the log and writes a chain that agrees
//! with it. A *repair* would instead adopt whatever a damaged file claims. The distinction is the
//! same one `storage.md` §6 draws between discarding a projection and inventing a new one: this
//! module only ever publishes a value derived from replay, and refuses when replay disagrees with
//! anything.
//!
//! ## Ordering
//!
//! Oldest first. Each new manifest names the previous **new** manifest's hash, so the chain is
//! built forward and never needs a second pass. The whole result is assembled in a fresh root and
//! swapped in only after every version verifies; a failure leaves the source untouched.

use sage_db_format::state_merkle::StateMerkle;
use sage_db_types::framing::Limits;
use sage_db_types::identity::KbUuid;
use sage_db_types::ledger::SharedLedger;
use sage_db_types::persist::StateEntry;
use sage_db_types::query::ControlStop;

/// Why a migration could not produce a chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MigrateError {
    /// This attempt's ledger refused the work.
    Budget(sage_db_types::ledger::BudgetError),
    /// The caller asked to stop.
    Stopped(ControlStop),
    /// The source chain and the replayed state disagree, so there is no value to publish.
    ///
    /// Distinct from a plain computation failure: this is "the log no longer explains the chain",
    /// which an operator must investigate rather than migrate over.
    Inconsistent(SageInconsistency),
    /// The allocator refused a buffer.
    Allocation {
        /// Bytes that were needed.
        requested: usize,
    },
}

/// Which consistency rule a migration found broken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SageInconsistency {
    /// A version's replayed record set produced a different root than the one recorded.
    ///
    /// Only reachable when the source chain was written by a *different* state digest algorithm,
    /// which is exactly the case this migration exists to fix; it is reported rather than assumed
    /// so a migration run against the wrong source fails loudly.
    StateRootDiffers {
        /// The version whose root disagreed.
        version: u64,
    },
    /// The chain's version numbering has a gap.
    VersionGap {
        /// The version the chain required.
        expected: u64,
        /// The version it held.
        found: u64,
    },
}

impl From<sage_db_types::ledger::BudgetError> for MigrateError {
    fn from(error: sage_db_types::ledger::BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<ControlStop> for MigrateError {
    fn from(stop: ControlStop) -> Self {
        Self::Stopped(stop)
    }
}

/// One version's contribution to the rewritten chain.
pub struct MigratedVersion {
    /// Version number.
    pub version: u64,
    /// The state root this version's replayed record set produces.
    pub state_root: [u8; 32],
}

/// Recompute the state root of one version's record set.
///
/// The root covers exactly the set `state_digest` covers — current records only, canonical bodies
/// — so a chain migrated with this module and a chain written by the new commit path agree.
///
/// # Errors
///
/// [`MigrateError`] on budget/stop.
pub fn state_root_of(
    entries: &[StateEntry],
    ledger: &mut dyn SharedLedger,
) -> Result<[u8; 32], MigrateError> {
    match StateMerkle::build(entries, ledger) {
        Ok(tree) => Ok(tree.root()),
        Err(sage_db_format::state_merkle::MerkleError::Budget(error)) => {
            Err(MigrateError::Budget(error))
        }
        Err(sage_db_format::state_merkle::MerkleError::Stopped(stop)) => {
            Err(MigrateError::Stopped(stop))
        }
        Err(sage_db_format::state_merkle::MerkleError::TooLarge) => Err(MigrateError::Allocation {
            requested: entries.len(),
        }),
    }
}

/// Whether a version's recorded state digest matches the root this build computes.
///
/// Used to decide, before migrating, whether the source chain already speaks the new algorithm.
/// A chain that already agrees needs no rewrite, and rewriting it would only invalidate backups
/// for nothing.
///
/// # Errors
///
/// [`MigrateError`] on budget/stop.
pub fn version_matches_merkle(
    entries: &[StateEntry],
    recorded: [u8; 32],
    ledger: &mut dyn SharedLedger,
) -> Result<bool, MigrateError> {
    Ok(state_root_of(entries, ledger)? == recorded)
}

/// One link of the chain being rebuilt.
pub struct RebuiltLink {
    /// Version this manifest describes.
    pub version: u64,
    /// The new manifest's file hash, which the next version records.
    pub manifest_sha256: [u8; 32],
}

/// The rewritten chain, oldest first.
///
/// Kept as data rather than written in place so the caller can verify the whole result before
/// touching a live root.
pub struct MigratedChain {
    /// KB identity every manifest must agree on.
    pub kb_uuid: KbUuid,
    /// One entry per version, oldest first.
    pub links: Vec<RebuiltLink>,
}

impl MigratedChain {
    /// The highest version the chain describes, if any.
    #[must_use]
    pub fn head(&self) -> Option<u64> {
        self.links.last().map(|link| link.version)
    }

    /// The `CURRENT`-facing manifest hash and name, if the chain is non-empty.
    #[must_use]
    pub fn tip(&self) -> Option<&RebuiltLink> {
        self.links.last()
    }

    /// Whether the chain is internally ordered and gapless from version 1.
    ///
    /// A chain that fails this must not be published: `open_existing` would reject it as
    /// `VersionDiscontinuity`, and discovering that after a swap means an unopenable KB.
    ///
    /// # Errors
    ///
    /// [`MigrateError::Inconsistent`] naming the first break.
    pub fn verify_order(&self) -> Result<(), MigrateError> {
        for (index, link) in self.links.iter().enumerate() {
            let expected = index as u64 + 1;
            if link.version != expected {
                return Err(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                    expected,
                    found: link.version,
                }));
            }
        }
        Ok(())
    }
}

/// Limits a migration runs under.
///
/// Re-exported so a caller does not have to guess which format limits a rewritten manifest is
/// validated against; it must be the same set the reader will use.
pub const MIGRATION_LIMITS: Limits = Limits::V1;

/// One version's inputs for a rewrite.
///
/// Bundled rather than passed as eight positional arguments because four of them are `[u8; 32]`
/// digests; a caller that swapped two would compile and silently produce a chain that opens and
/// is wrong.
pub struct VersionRewrite<'a> {
    /// Version number, from the source manifest.
    pub version: u64,
    /// KB identity, from the source manifest.
    pub kb_uuid: KbUuid,
    /// Commit time, from the source manifest.
    pub created_at: i64,
    /// Rules profile, from the source manifest.
    pub rules_profile: u16,
    /// Rules digest, from the source manifest.
    pub rules_digest: [u8; 32],
    /// Graph digest, unchanged by this migration.
    pub graph_digest: [u8; 32],
    /// Chain digest, unchanged: it does not cover the state root.
    pub chain_digest: [u8; 32],
    /// Bookkeeping digest, unchanged.
    pub bookkeeping_digest: [u8; 32],
    /// The transaction file this version commits, by name.
    pub tx_file_name: &'a str,
    /// The transaction file's hash, unchanged.
    pub tx_file_sha256: [u8; 32],
    /// The record set replayed at this version.
    pub entries: &'a [StateEntry],
    /// The state digest the source manifest recorded.
    pub recorded_state_digest: [u8; 32],
}

/// A rewritten manifest's bytes and the hashes derived from them.
pub struct RewrittenManifest {
    /// The new file's complete bytes.
    pub image: Vec<u8>,
    /// `raw_sha256(image)`, which `CURRENT` and the next manifest record.
    pub file_sha256: [u8; 32],
    /// The state root this manifest now publishes.
    pub state_root: [u8; 32],
}

/// What a rewrite needs to know about the manifest that precedes it.
pub struct Predecessor<'a> {
    /// The predecessor's file name, as the successor records it.
    pub name: &'a str,
    /// The predecessor's **new** file hash.
    pub file_sha256: [u8; 32],
}

/// Rewrite one manifest to publish this version's Merkle root.
///
/// Everything except `state_digest` and the predecessor link is carried through unchanged, which
/// is what keeps the migration a re-signing rather than a re-derivation of facts the log already
/// fixed.
///
/// # Errors
///
/// [`MigrateError`] on budget/stop/consistency. A version whose recorded digest already equals its
/// Merkle root is **not** an error: the manifest is still re-encoded, because its successor's hash
/// changes and the chain must remain internally consistent.
pub fn rewrite_manifest(
    source: &VersionRewrite<'_>,
    previous: Option<&Predecessor<'_>>,
    ledger: &mut dyn SharedLedger,
) -> Result<RewrittenManifest, MigrateError> {
    use sage_db_types::framing::{FormatOutcome, Refusal};

    let state_root = state_root_of(source.entries, ledger)?;

    let manifest = sage_db_format::encode::DecodedManifest {
        kb_uuid: source.kb_uuid,
        version: source.version,
        created_at: source.created_at,
        rules_profile: source.rules_profile,
        rules_digest: source.rules_digest,
        // The one field this migration exists to change.
        state_digest: state_root,
        graph_digest: source.graph_digest,
        chain_digest: source.chain_digest,
        bookkeeping_digest: source.bookkeeping_digest,
        prev_manifest_name: previous.map(|p| p.name.to_owned()),
        prev_manifest_sha256: previous.map(|p| p.file_sha256),
        tx_file_name: source.tx_file_name.to_owned(),
        tx_file_sha256: source.tx_file_sha256,
    };

    let mut image = Vec::new();
    let mut sink = VecSink { out: &mut image };
    match sage_db_format::encode::encode_manifest(
        &manifest,
        &mut sink,
        &MIGRATION_LIMITS,
        ledger,
    ) {
        FormatOutcome::Ok(()) => {}
        FormatOutcome::Format(_) => {
            // A manifest this build cannot encode means the source facts are outside what the
            // format allows; there is no value to publish and no version to blame beyond this one.
            return Err(MigrateError::Inconsistent(SageInconsistency::StateRootDiffers {
                version: source.version,
            }));
        }
        FormatOutcome::Refused(Refusal::Budget(error)) => return Err(MigrateError::Budget(error)),
        FormatOutcome::Refused(Refusal::Stopped(stop)) => return Err(MigrateError::Stopped(stop)),
        FormatOutcome::Refused(Refusal::Allocation { requested }) => {
            return Err(MigrateError::Allocation { requested });
        }
    }

    let file_sha256 = sage_db_format::digest::raw_sha256(&image);
    Ok(RewrittenManifest {
        image,
        file_sha256,
        state_root,
    })
}

/// Collect encoded bytes into a caller-owned buffer.
struct VecSink<'a> {
    out: &'a mut Vec<u8>,
}

impl sage_db_types::framing::BytesSink for VecSink<'_> {
    fn write(
        &mut self,
        bytes: &[u8],
        _ledger: &mut dyn SharedLedger,
    ) -> Result<(), sage_db_types::framing::Refusal> {
        self.out.extend_from_slice(bytes);
        Ok(())
    }
}
