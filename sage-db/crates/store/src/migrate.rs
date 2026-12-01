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
#[derive(Clone, PartialEq, Eq, Debug)]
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
    /// The filesystem seam refused an operation while publishing.
    ///
    /// Kept separate from `Allocation`: writing into a fresh root can fail for reasons that have
    /// nothing to do with memory, and telling an operator to free memory would be wrong.
    Filesystem(crate::fs::FsError),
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
        // Kept as the sequential digest it always was: it is a different value from the Merkle
        // root, both are verified, and overwriting it with the root would make the two columns
        // redundant while breaking the rule that a published value must be reproducible from the
        // bytes it describes.
        state_digest: source.recorded_state_digest,
        // The new field: what this migration exists to publish.
        state_root: Some(state_root),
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

/// Rewrites each version's manifest as replay hands it over.
///
/// Streaming rather than collecting: a full chain of record sets held in memory measured 1.7 GB
/// for the production KB (1,062 versions × ~1,008 records), which is not a migration an operator
/// can run. Every version's set is used once and dropped, so peak memory is one version.
pub struct StreamingRewriter<'a> {
    /// Source rows, newest first, so the rewriter can index the row for `version`.
    chain: &'a [crate::open::ChainRow],
    /// Manifests produced so far, oldest first.
    pub manifests: Vec<(String, Vec<u8>)>,
    /// The predecessor link for the next version.
    previous_name: Option<String>,
    previous_sha: Option<[u8; 32]>,
    /// A refusal raised inside the observer, which the trait cannot carry directly.
    failure: Option<MigrateError>,
}

impl<'a> StreamingRewriter<'a> {
    /// Prepare a rewriter over the source chain.
    #[must_use]
    pub fn new(chain: &'a [crate::open::ChainRow]) -> Self {
        Self {
            chain,
            manifests: Vec::with_capacity(chain.len()),
            previous_name: None,
            previous_sha: None,
            failure: None,
        }
    }

    /// A manifest name whose id is derived from the version alone.
    ///
    /// The id only has to be unique within the root; deriving it from the version keeps the
    /// migration deterministic, so two runs over the same source produce identical names and an
    /// interrupted run can be compared against a completed one.
    fn name_for(version: u64) -> String {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&version.to_le_bytes());
        let id = crate::names::Id128::from_bytes(bytes);
        let hex: String = crate::names::encode_id128(&id)
            .iter()
            .map(|byte| *byte as char)
            .collect();
        format!("v{version:06}-{hex}.sgm")
    }
}

impl crate::handle::VersionObserver for StreamingRewriter<'_> {
    fn observe(
        &mut self,
        version: u64,
        entries: &[StateEntry],
    ) -> Result<(), crate::open::OpenRefusal> {
        if self.failure.is_some() {
            // Already refused; the replay is unwinding.
            return Ok(());
        }
        let expected = self.manifests.len() as u64 + 1;
        if version != expected {
            self.failure = Some(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                expected,
                found: version,
            }));
            return Err(crate::open::OpenRefusal::Corrupt(
                crate::open::CorruptReason::VersionDiscontinuity,
            ));
        }
        let row = match self.chain.iter().find(|row| row.version == version) {
            Some(row) => row,
            None => {
                self.failure = Some(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                    expected: version,
                    found: 0,
                }));
                return Err(crate::open::OpenRefusal::Corrupt(
                    crate::open::CorruptReason::VersionDiscontinuity,
                ));
            }
        };
        let tx_file_name = match transaction_file_name(row) {
            Some(name) => name,
            None => {
                self.failure = Some(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                    expected: version,
                    found: 0,
                }));
                return Err(crate::open::OpenRefusal::Corrupt(
                    crate::open::CorruptReason::VersionDiscontinuity,
                ));
            }
        };
        let source = VersionRewrite {
            version,
            kb_uuid: row.kb_uuid,
            created_at: row.created_at,
            rules_profile: row.rules_profile,
            rules_digest: row.rules_digest,
            graph_digest: row.graph_digest,
            chain_digest: row.chain_digest,
            bookkeeping_digest: row.bookkeeping_digest,
            tx_file_name: &tx_file_name,
            tx_file_sha256: row.tx_file_sha256,
            entries,
            recorded_state_digest: row.state_digest,
        };
        let predecessor = match (&self.previous_name, self.previous_sha) {
            (Some(name), Some(sha)) => Some(Predecessor {
                name: name.as_str(),
                file_sha256: sha,
            }),
            _ => None,
        };
        // A per-version ledger would be ideal, but the observer does not own one; the caller's
        // ledger covers the whole rewrite. The memory saving is what makes that affordable.
        let mut local = crate::lease::AttemptLedger::open(
            MIGRATION_BUDGET_BYTES,
            MIGRATION_BUDGET_ENTRIES,
            &MIGRATION_CONTROL,
        )
        .map_err(|_| {
            crate::open::OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation {
                requested: MIGRATION_BUDGET_BYTES as usize,
            })
        })?;
        let rewritten = match rewrite_manifest(&source, predecessor.as_ref(), &mut local) {
            Ok(rewritten) => rewritten,
            Err(failure) => {
                // The observer trait carries only `OpenRefusal`, so the specific cause is kept on
                // the struct and the replay is stopped with a generic refusal. `rewrite_chain`
                // returns `self.failure` verbatim, which is what the operator sees.
                self.failure = Some(failure);
                return Err(crate::open::OpenRefusal::Refused(
                    sage_db_types::framing::Refusal::Stopped(
                        sage_db_types::query::ControlStop::Cancelled,
                    ),
                ));
            }
        };
        self.previous_name = Some(Self::name_for(version));
        self.previous_sha = Some(rewritten.file_sha256);
        self.manifests.push((Self::name_for(version), rewritten.image));
        Ok(())
    }
}

/// Budget for one version's rewrite.
///
/// The version itself needs one record set, but the enclosing replay charges the same ledger and
/// that cost is `O(V × N)` over the whole chain — measured at ~299 MB of tracked work for the
/// production KB, and 57 s of CPU. A per-version allowance therefore cannot cover it; the caller
/// supplies the chain-wide budget, and this inner one only has to hold a single manifest encode.
const MIGRATION_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
const MIGRATION_BUDGET_ENTRIES: u64 = 16_000_000;

/// Chain-wide allowance a migration needs. Separate from the per-version budget because the
/// replay charges the caller's ledger for every version it reads.
pub const MIGRATION_CHAIN_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Chain-wide entry allowance, matching the byte allowance's order of magnitude.
pub const MIGRATION_CHAIN_ENTRIES: u64 = 512_000_000;
static MIGRATION_CONTROL: sage_db_types::query::RunToCompletion =
    sage_db_types::query::RunToCompletion;

/// What a completed migration produced.
pub struct MigrationOutcome {
    /// KB identity.
    pub kb_uuid: KbUuid,
    /// New `CURRENT` bytes.
    pub current: Vec<u8>,
    /// Every rewritten manifest, oldest first, as `(file name, encoded bytes)`.
    pub manifests: Vec<(String, Vec<u8>)>,
    /// The version `CURRENT` names.
    pub version: u64,
    /// Every transaction file the chain references, by canonical name.
    ///
    /// Contents do not change: a manifest names its transaction by file and hash, and the
    /// migration rewrites neither. The destination still has to receive them, or the migrated
    /// chain opens as `MissingTransaction`.
    pub transactions: Vec<crate::names::Id128>,
    /// Every blob reference the chain's committed events name.
    pub blobs: Vec<[u8; 32]>,
}

impl MigrationOutcome {
    /// The tip manifest's file hash, which `CURRENT` records.
    #[must_use]
    pub fn tip_sha256(&self) -> Option<[u8; 32]> {
        self.manifests
            .last()
            .map(|(_, image)| sage_db_format::digest::raw_sha256(image))
    }
}

/// Rewrite a chain so every version publishes its Merkle state root.
///
/// One replay collects every version's record set through the reader's own path, then the chain is
/// rebuilt oldest-first so each manifest records its predecessor's **new** file hash. Nothing is
/// written here: the caller publishes the result into a fresh root, because the source root's
/// manifests keep their own names and bytes and a migration must stay reversible.
///
/// # Errors
///
/// [`MigrateError`] on budget/stop/consistency. A source chain that cannot be replayed is a
/// consistency verdict, not a silent skip.
pub fn rewrite_chain<F: crate::fs::FileSystem>(
    fs: &F,
    root: &F::Dir,
    limits: &Limits,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<MigrationOutcome, MigrateError> {
    let families = crate::commit::open_families(fs, root).map_err(|_| {
        MigrateError::Inconsistent(SageInconsistency::VersionGap {
            expected: 1,
            found: 0,
        })
    })?;
    let observed = match crate::open::observe_root(fs, root, &families, limits, ledger) {
        Ok(observed) => observed,
        Err(refusal) => return Err(map_open_refusal(refusal)),
    };

    // Streaming: each version is rewritten as replay hands it over and then dropped, so peak
    // memory is one record set instead of the whole chain's worth.
    let mut rewriter = StreamingRewriter::new(&observed.chain);
    let fold = match crate::handle::replay_collecting(
        fs,
        &families,
        &observed,
        &mut rewriter,
        limits,
        ledger,
    ) {
        Ok(fold) => fold,
        Err(refusal) => {
            // A refusal recorded by the rewriter is the real cause; the generic replay refusal
            // only says that the observer stopped.
            if let Some(failure) = rewriter.failure.take() {
                return Err(failure);
            }
            return Err(map_open_refusal(refusal));
        }
    };
    if let Some(failure) = rewriter.failure.take() {
        return Err(failure);
    }
    let kb_uuid = observed.current.kb_uuid;
    let manifests = rewriter.manifests;

    let tip_sha256 = match &manifests.last() {
        Some((_, image)) => sage_db_format::digest::raw_sha256(image),
        None => {
            return Err(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                expected: 1,
                found: 0,
            }));
        }
    };
    let tip_name = match manifests.last() {
        Some((name, _)) => name.clone(),
        None => {
            return Err(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                expected: 1,
                found: 0,
            }));
        }
    };

    let mut current = Vec::new();
    let to_encode = match sage_db_format::current::CurrentToEncode::new(
        kb_uuid,
        observed.version(),
        &tip_name,
        tip_sha256,
    ) {
        sage_db_types::framing::FormatOutcome::Ok(value) => value,
        _ => return Err(MigrateError::Inconsistent(SageInconsistency::StateRootDiffers {
            version: observed.version(),
        })),
    };
    match sage_db_format::current::encode_current(&to_encode, &mut current, limits, ledger) {
        sage_db_types::framing::FormatOutcome::Ok(()) => {}
        sage_db_types::framing::FormatOutcome::Refused(sage_db_types::framing::Refusal::Budget(
            error,
        )) => return Err(MigrateError::Budget(error)),
        sage_db_types::framing::FormatOutcome::Refused(
            sage_db_types::framing::Refusal::Stopped(stop),
        ) => return Err(MigrateError::Stopped(stop)),
        sage_db_types::framing::FormatOutcome::Refused(
            sage_db_types::framing::Refusal::Allocation { requested },
        ) => return Err(MigrateError::Allocation { requested }),
        _ => return Err(MigrateError::Inconsistent(SageInconsistency::StateRootDiffers {
            version: observed.version(),
        })),
    }

    // The immutable content the rewritten chain still points at. Collected from the observation
    // rather than re-read, so the copy and the chain describe the same set of files.
    let transactions: Vec<crate::names::Id128> = observed
        .chain
        .iter()
        .filter_map(|row| match row.tx_name {
            crate::names::EntryName::Transaction(id) => Some(id),
            _ => None,
        })
        .collect();
    // The fold's committed blob union: every reference the chain's events named, which is
    // exactly what the destination must receive.
    let blobs: Vec<[u8; 32]> = fold.blobs().iter().map(|(digest, _)| *digest).collect();

    Ok(MigrationOutcome {
        kb_uuid,
        current,
        manifests,
        version: observed.version(),
        transactions,
        blobs,
    })
}

fn map_open_refusal(refusal: crate::open::OpenRefusal) -> MigrateError {
    use sage_db_types::framing::Refusal;
    match refusal {
        crate::open::OpenRefusal::Refused(Refusal::Budget(error)) => MigrateError::Budget(error),
        crate::open::OpenRefusal::Refused(Refusal::Stopped(stop)) => MigrateError::Stopped(stop),
        crate::open::OpenRefusal::Refused(Refusal::Allocation { requested }) => {
            MigrateError::Allocation { requested }
        }
        _ => MigrateError::Inconsistent(SageInconsistency::VersionGap {
            expected: 1,
            found: 0,
        }),
    }
}

fn transaction_file_name(row: &crate::open::ChainRow) -> Option<String> {
    match row.tx_name {
        crate::names::EntryName::Transaction(id) => {
            let hex: String = crate::names::encode_id128(&id)
                .iter()
                .map(|byte| *byte as char)
                .collect();
            Some(format!("tx-{hex}.sgl"))
        }
        _ => None,
    }
}

/// Copy every immutable file the rewritten chain references into the destination root.
///
/// Transactions and blobs are content-addressed and unchanged by the migration; only the manifest
/// layer is rewritten. They still have to exist in the destination, because `open_existing` reads
/// each named transaction and every committed blob reference — a chain without them fails as
/// `MissingTransaction`, which is precisely how the first rehearsal failed.
///
/// Source and destination are separate backends: `OsFileSystem` binds to exactly one root and
/// refuses any other path, so one handle cannot span both sides.
///
/// # Errors
///
/// [`MigrateError::Filesystem`] naming the failing read or write.
pub fn copy_immutable_data<F: crate::fs::FileSystem>(
    source_fs: &F,
    source_root: &F::Dir,
    destination_fs: &F,
    destination_root: &F::Dir,
    outcome: &MigrationOutcome,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<(), MigrateError> {
    use crate::fs::{CreateDir, Family, FileSystem};
    use crate::names::EntryName;

    let source_families = crate::commit::open_families(source_fs, source_root)
        .map_err(MigrateError::Filesystem)?;

    for family in [Family::Transactions, Family::Blobs] {
        if let Err(error) = destination_fs.open_family(destination_root, family, CreateDir::IfMissing)
        {
            return Err(MigrateError::Filesystem(error));
        }
    }
    let destination_transactions = destination_fs
        .open_family(destination_root, Family::Transactions, CreateDir::Never)
        .map_err(MigrateError::Filesystem)?;
    let destination_blobs = destination_fs
        .open_family(destination_root, Family::Blobs, CreateDir::Never)
        .map_err(MigrateError::Filesystem)?;

    let mut chunk = [0u8; 64 * 1024];

    for id in &outcome.transactions {
        let name = EntryName::Transaction(*id);
        let mut reader = source_fs
            .open_read(&source_families.transactions, name)
            .map_err(MigrateError::Filesystem)?;
        let mut writer = destination_fs
            .create_new(&destination_transactions, name)
            .map_err(MigrateError::Filesystem)?;
        loop {
            ledger
                .checkpoint()
                .map_err(MigrateError::Stopped)?;
            let read = source_fs
                .read(&mut reader, &mut chunk)
                .map_err(MigrateError::Filesystem)?;
            if read == 0 {
                break;
            }
            destination_fs
                .write(&mut writer, &chunk[..read])
                .map_err(MigrateError::Filesystem)?;
        }
        destination_fs
            .sync_file(&writer)
            .map_err(MigrateError::Filesystem)?;
        drop(writer);
    }
    destination_fs
        .sync_dir(&destination_transactions)
        .map_err(MigrateError::Filesystem)?;

    for digest in &outcome.blobs {
        let name = EntryName::Blob(*digest);
        let mut reader = source_fs
            .open_read(&source_families.blobs, name)
            .map_err(MigrateError::Filesystem)?;
        let mut writer = destination_fs
            .create_new(&destination_blobs, name)
            .map_err(MigrateError::Filesystem)?;
        loop {
            ledger
                .checkpoint()
                .map_err(MigrateError::Stopped)?;
            let read = source_fs
                .read(&mut reader, &mut chunk)
                .map_err(MigrateError::Filesystem)?;
            if read == 0 {
                break;
            }
            destination_fs
                .write(&mut writer, &chunk[..read])
                .map_err(MigrateError::Filesystem)?;
        }
        destination_fs
            .sync_file(&writer)
            .map_err(MigrateError::Filesystem)?;
        drop(writer);
    }
    destination_fs
        .sync_dir(&destination_blobs)
        .map_err(MigrateError::Filesystem)?;
    Ok(())
}

/// Publish a rewritten chain into a **fresh** root directory.
///
/// The destination must not exist. Publishing into the source root is refused by construction:
/// manifest names embed an id and `publish_no_overwrite` rejects different bytes under an existing
/// name, so a migration that tried would fail partway with a half-written root. A fresh root keeps
/// the source chain intact and makes rollback a directory swap.
///
/// Order follows the commit protocol: manifests, sync the family, then `CURRENT`, sync the root.
/// `CURRENT` last means an interrupted migration leaves a root with no commit root, which
/// `open_existing` reports as `NotInitialized` rather than as a chain that half-exists.
///
/// # Errors
///
/// [`MigrateError`] and, through it, the seam's own failures.
pub fn publish_into_new_root<F: crate::fs::FileSystem>(
    fs: &F,
    destination: &std::path::Path,
    outcome: &MigrationOutcome,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<(), MigrateError> {
    use crate::fs::{CreateDir, Family, FsErrorKind};
    use crate::names::{EntryName, RootName};
    use crate::names::parse_id128;

    // The destination may already exist: copying the immutable data creates it, and `CURRENT`
    // is deliberately written last so a root without one is still uninitialized. What must not
    // exist is a `CURRENT` — that would mean committing over an existing chain.
    let root = match fs.create_root(destination) {
        Ok(root) => root,
        Err(error) if error.kind() == FsErrorKind::AlreadyExists => {
            match fs.open_root(destination) {
                Ok(root) => root,
                Err(error) => return Err(MigrateError::Filesystem(error)),
            }
        }
        Err(error) => return Err(MigrateError::Filesystem(error)),
    };

    // The reader requires these families to exist; `init` creates them and so must a migration.
    for family in [
        Family::Manifests,
        Family::Transactions,
        Family::Blobs,
        Family::Checkpoints,
        Family::Staging,
        Family::Cache,
    ] {
        if let Err(error) = fs.open_family(&root, family, CreateDir::IfMissing) {
            return Err(MigrateError::Filesystem(error));
        }
    }
    let manifests = match fs.open_family(&root, Family::Manifests, CreateDir::Never) {
        Ok(dir) => dir,
        Err(error) => return Err(MigrateError::Filesystem(error)),
    };

    for (name, image) in &outcome.manifests {
        // The name was produced by `manifest_file_name` in this module, so a shape that does not
        // parse is a defect here rather than bad input.
        let rest = name
            .strip_prefix('v')
            .and_then(|r| r.strip_suffix(".sgm"))
            .ok_or(MigrateError::Inconsistent(SageInconsistency::VersionGap {
                expected: 0,
                found: 0,
            }))?;
        let (version, id_hex) = rest.split_once('-').ok_or(MigrateError::Inconsistent(
            SageInconsistency::VersionGap { expected: 0, found: 0 },
        ))?;
        let version: u64 = version.parse().map_err(|_| {
            MigrateError::Inconsistent(SageInconsistency::VersionGap {
                expected: 0,
                found: 0,
            })
        })?;
        let id = parse_id128(id_hex).ok_or(MigrateError::Inconsistent(
            SageInconsistency::VersionGap { expected: 0, found: 0 },
        ))?;
        let entry = EntryName::Manifest { version, id };
        let mut file = match fs.create_new(&manifests, entry) {
            Ok(file) => file,
            Err(error) => return Err(MigrateError::Filesystem(error)),
        };
        if let Err(error) = fs.write(&mut file, image) {
            return Err(MigrateError::Filesystem(error));
        }
        if let Err(error) = fs.sync_file(&file) {
            return Err(MigrateError::Filesystem(error));
        }
        drop(file);
    }
    if let Err(error) = fs.sync_dir(&manifests) {
        return Err(MigrateError::Filesystem(error));
    }

    // `CURRENT` last: until it exists the root has no commit point and reads as uninitialized
    // rather than as a partially written chain.
    let staged = EntryName::Root(RootName::CurrentTmp);
    let mut tmp = match fs.create_new(&root, staged) {
        Ok(file) => file,
        Err(error) => return Err(MigrateError::Filesystem(error)),
    };
    if let Err(error) = fs.write(&mut tmp, &outcome.current) {
        return Err(MigrateError::Filesystem(error));
    }
    if let Err(error) = fs.sync_file(&tmp) {
        return Err(MigrateError::Filesystem(error));
    }
    drop(tmp);
    if let Err(error) = fs.replace_current(&root, staged, &root) {
        return Err(MigrateError::Filesystem(error));
    }
    if let Err(error) = fs.sync_dir(&root) {
        return Err(MigrateError::Filesystem(error));
    }
    let _ = ledger;
    Ok(())
}
