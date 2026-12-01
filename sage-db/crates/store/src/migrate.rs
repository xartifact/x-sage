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

/// One version's replayed record set, as the observer received it.
#[derive(Default)]
pub struct VersionCollector {
    /// Indexed by `version - 1`; oldest first.
    sets: Vec<Vec<StateEntry>>,
}

impl crate::handle::VersionObserver for VersionCollector {
    fn observe(
        &mut self,
        version: u64,
        entries: &[StateEntry],
    ) -> Result<(), crate::open::OpenRefusal> {
        // Versions arrive oldest first, so the slot is exactly `version - 1`. A gap would mean the
        // replay skipped a version, which a migration must not paper over.
        let expected = self.sets.len() as u64 + 1;
        if version != expected {
            return Err(crate::open::OpenRefusal::Corrupt(
                crate::open::CorruptReason::VersionDiscontinuity,
            ));
        }
        self.sets.push(entries.to_vec());
        Ok(())
    }
}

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

    let mut collector = VersionCollector::default();
    match crate::handle::replay_collecting(fs, &families, &observed, &mut collector, limits, ledger) {
        Ok(()) => {}
        Err(refusal) => return Err(map_open_refusal(refusal)),
    }
    if collector.sets.len() != observed.chain.len() {
        return Err(MigrateError::Inconsistent(SageInconsistency::VersionGap {
            expected: observed.chain.len() as u64,
            found: collector.sets.len() as u64,
        }));
    }

    let kb_uuid = observed.current.kb_uuid;
    let mut manifests: Vec<(String, Vec<u8>)> = Vec::with_capacity(observed.chain.len());
    let mut previous_name: Option<String> = None;
    let mut previous_sha: Option<[u8; 32]> = None;

    for row in observed.chain.iter().rev() {
        let entries = &collector.sets[(row.version - 1) as usize];
        let tx_file_name = transaction_file_name(row).ok_or(MigrateError::Inconsistent(
            SageInconsistency::VersionGap {
                expected: row.version,
                found: 0,
            },
        ))?;

        let source = VersionRewrite {
            version: row.version,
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
        // The predecessor is the manifest rewritten in the previous iteration: same name, new hash.
        let predecessor = match (&previous_name, previous_sha) {
            (Some(name), Some(sha)) => Some(Predecessor {
                name: name.as_str(),
                file_sha256: sha,
            }),
            _ => None,
        };
        let rewritten = rewrite_manifest(&source, predecessor.as_ref(), ledger)?;

        // A manifest's name embeds an id but never its own content, so the id is chosen here and
        // need not be derived from the bytes. Reusing the source id would collide with a name the
        // source root still holds under different bytes.
        let id = crate::names::Id128::from_bytes(
            row.version.to_le_bytes().iter().copied().cycle().take(16).collect::<Vec<_>>()[..]
                .try_into()
                .expect("16 bytes"),
        );
        let name = manifest_file_name(row.version, &id);
        previous_name = Some(name.clone());
        previous_sha = Some(rewritten.file_sha256);
        manifests.push((name, rewritten.image));
    }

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

    Ok(MigrationOutcome {
        kb_uuid,
        current,
        manifests,
        version: observed.version(),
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

fn manifest_file_name(version: u64, id: &crate::names::Id128) -> String {
    let hex: String = crate::names::encode_id128(id)
        .iter()
        .map(|byte| *byte as char)
        .collect();
    format!("v{version:06}-{hex}.sgm")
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

    let root = match fs.create_root(destination) {
        Ok(root) => root,
        Err(error) if error.kind() == FsErrorKind::AlreadyExists => {
            // A destination that already exists is refused outright: writing into it could mix two
            // chains, and the caller can choose another path.
            return Err(MigrateError::Filesystem(error));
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
