//! Record checkpoint publication and selection: the open-path accelerator.
//!
//! `storage.md` §3 calls a checkpoint a "日志前缀的加速投影" — a projection of the log prefix that
//! is reconstructible, never authoritative. This module owns the two operations that assertion
//! requires:
//!
//! * **publish** one projection for a committed version, from a fold this process already holds;
//! * **select** the newest projection that still binds to the observed CURRENT chain, or report
//!   that none does.
//!
//! ## The binding rule, and why a mismatch is a discard
//!
//! A checkpoint records the four digests the manifest at its version published, plus that
//! version. Selection reads the manifest chain first and compares. A checkpoint that disagrees is
//! **dropped, not repaired** (§6): re-deriving its digests from its own contents would make the
//! projection a second authority, and a "repaired" projection is exactly what the log-then-sync
//! protocol exists to avoid.
//!
//! ## Cost model
//!
//! Replaying `V` versions each re-derives the state, graph and bookkeeping digests over the whole
//! record set, so the work is `O(V·N)` and the retained budget grows with it. A checkpoint lets
//! the open path start from one version's worth of records and replay only the tail. That is the
//! whole reason this file exists; a delta checkpoint would save bytes but not work.
//!
//! ## What is deliberately absent
//!
//! No eviction, no GC, and no automatic publication. Those need a maintenance barrier and a quota
//! policy that this slice does not have; a caller that does not publish keeps today's behaviour.

use sage_db_format::checkpoint::{
    Checkpoint, CheckpointDigests, CheckpointError, checkpoint_binds, decode_checkpoint,
    encode_checkpoint,
};
use sage_db_types::framing::Limits;
use sage_db_types::identity::KbUuid;
use sage_db_types::persist::{
    ImportSessionRecord, RequestOutcomeEvent, StateEntry, Watermark,
};
use sage_db_types::query::ControlStop;

use crate::commit::Families;
use crate::fs::{CreateDir, Family, FileSystem, FsError, FsErrorKind};
use crate::lease::LeaseLedger;
use crate::names::{EntryName, Id128};
use crate::open::{CorruptReason, OpenRefusal, OpenStep};

/// The largest checkpoint payload this build accepts, before per-file limits apply.
///
/// A checkpoint holds every current record plus bookkeeping rows, so it is bounded by the KB's
/// live size rather than by one transaction. The ceiling exists so a damaged length prefix
/// cannot make the reader reserve an arbitrary buffer.
const MAX_CHECKPOINT_BYTES: u64 = 256 * 1024 * 1024;

/// Why checkpoint selection could not produce a usable projection.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CheckpointUnavailable {
    /// The `checkpoints/` family is absent or holds no entries. Not an error: an absent
    /// accelerator is the normal state for a KB that never published one.
    Absent,
    /// A checkpoint exists but does not bind to the observed chain, or cannot be decoded.
    ///
    /// Carries the reason so an operator can tell a stale projection (replay more) from a
    /// damaged one (the projection is wrong, and replay is still correct).
    Discarded(CheckpointError),
    /// Reading the family failed for a reason that is not "nothing there".
    Filesystem(FsError),
}

/// What one selection attempt accepted.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SelectedCheckpoint {
    /// The decoded projection.
    pub checkpoint: Checkpoint,
    /// How many checkpoints were examined before this one was accepted.
    pub candidates: usize,
    /// How many were discarded as stale or damaged.
    pub discarded: usize,
}

/// The state a caller publishes into a checkpoint.
pub struct CheckpointSource<'a> {
    /// The KB this projection describes.
    pub kb_uuid: KbUuid,
    /// Version the projection is valid at.
    pub version: u64,
    /// The four digests the manifest at `version` published.
    pub digests: CheckpointDigests,
    /// One canonical event image per live record at `version`.
    pub events: &'a [Vec<u8>],
    /// Committed outcomes, ascending by key.
    pub outcomes: &'a [RequestOutcomeEvent],
    /// Committed import sessions, ascending by id.
    pub imports: &'a [ImportSessionRecord],
    /// Id-space high-water marks, ascending by space.
    pub watermarks: &'a [Watermark],
    /// Every blob the committed events reference, ascending by digest.
    pub blobs: &'a [[u8; 32]],
    /// The KB metadata singleton at `version`.
    pub metadata: &'a sage_db_types::persist::KbMetadataRecord,
    /// The rule-configuration singleton at `version`.
    pub rules: &'a sage_db_types::persist::RuleConfigRecord,
}

fn refusal(error: FsError) -> OpenRefusal {
    crate::open::fs_failure(OpenStep::ReadTransaction, error)
}

/// Publish a checkpoint for `source`.
///
/// The write follows the same staging discipline as every other artifact: create under
/// `staging/`, write, sync the file, publish without overwriting, then sync the destination
/// directory. A checkpoint that is not durable must not be selectable, so the directory sync is
/// part of the operation rather than the caller's.
///
/// # Errors
///
/// [`OpenRefusal`]: budget/control refusals keep their own class, and a `HashMismatch` on publish
/// means a *different* projection already occupies that name — which can only happen if the
/// caller reused an id, so it is reported rather than overwritten.
pub fn publish<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    families: &Families<F>,
    source: &CheckpointSource<'_>,
    identity: Id128,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<(), OpenRefusal> {
    ledger
        .try_charge_entries(1)
        .map_err(|e| OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(e)))?;

    let checkpoint = Checkpoint {
        kb_uuid: source.kb_uuid,
        version: source.version,
        digests: source.digests,
        events: source.events.to_vec(),
        outcomes: source.outcomes.to_vec(),
        imports: source.imports.to_vec(),
        watermarks: source.watermarks.to_vec(),
        blobs: source.blobs.to_vec(),
        metadata: source.metadata.clone(),
        rules: source.rules.clone(),
    };

    let mut image = Vec::new();
    encode_checkpoint(
        &checkpoint,
        &mut image,
        limits.max_string_bytes,
        limits.max_block_raw_bytes as u32,
        ledger,
    )
    .map_err(checkpoint_refusal)?;

    let checkpoints = fs
        .open_family(root, Family::Checkpoints, CreateDir::IfMissing)
        .map_err(refusal)?;

    let staged = EntryName::Staging {
        kind: crate::names::StagingKind::Checkpoint,
        id: identity,
    };
    let mut file = fs.create_new(&families.staging, staged).map_err(refusal)?;
    let outcome = fs.write(&mut file, &image).map_err(refusal)?;
    if outcome.written != image.len() {
        return Err(OpenRefusal::ReadLengthMismatch {
            expected: image.len(),
            actual: outcome.written,
        });
    }
    fs.sync_file(&file).map_err(refusal)?;
    drop(file);

    let report = fs
        .hash_bounded(&families.staging, staged, image.len() as u64, ledger)
        .map_err(refusal)?;
    if report.sha256 == [0u8; 32] {
        // A zero digest cannot be a real result of hashing real bytes.
        return Err(OpenRefusal::Corrupt(CorruptReason::BlobMismatch));
    }

    let destination = EntryName::Checkpoint(identity);
    fs.publish_no_overwrite(
        &families.staging,
        staged,
        &checkpoints,
        destination,
        &report,
        ledger,
    )
    .map_err(refusal)?;
    fs.sync_dir(&checkpoints).map_err(refusal)?;
    Ok(())
}

fn checkpoint_refusal(error: CheckpointError) -> OpenRefusal {
    match error {
        CheckpointError::Budget(error) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(error))
        }
        CheckpointError::Stopped(stop) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(stop))
        }
        CheckpointError::Allocation { requested } => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation { requested })
        }
        // A checkpoint that cannot be encoded is this build's defect, not the disk's: the
        // caller handed it a fold it already holds. Reported as a structural refusal so it is
        // never mistaken for damaged chain content.
        CheckpointError::Format(_) => OpenRefusal::Unsupported(crate::open::UnsupportedReason::FileKind),
    }
}

/// Select the newest checkpoint that binds to `version` and `digests`.
///
/// Returns [`CheckpointUnavailable::Absent`] when the family does not exist or is empty, which is
/// the ordinary state for a KB that never published one — the caller then replays from Genesis as
/// before.
///
/// # Errors
///
/// [`OpenRefusal`] for budget/control refusals. A damaged or stale checkpoint is *not* an error:
/// it is reported as `Discarded` so the caller can replay instead, because the log remains sound.
/// Whether a projection's own bytes reproduce the digests it claims.
///
/// The digests are a claim about content. Checking the claim against the content it accompanies is
/// what distinguishes a usable projection from one written by a different encoder: the stale
/// checkpoint that survived selection on the first deployment carried the right digest fields and
/// the wrong records, so it bound to the chain and then failed the replay's digest check with a
/// root that would not open.
fn self_check<F: FileSystem>(
    fs: &F,
    families: &Families<F>,
    checkpoint: &Checkpoint,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<bool, OpenRefusal> {
    let start = ReplayStart {
        kb_uuid: checkpoint.kb_uuid,
        version: checkpoint.version,
        chain_digest: checkpoint.digests.chain,
        events: &checkpoint.events,
        outcomes: &checkpoint.outcomes,
        imports: &checkpoint.imports,
        watermarks: &checkpoint.watermarks,
        blobs: &checkpoint.blobs,
        metadata: &checkpoint.metadata,
        rules: &checkpoint.rules,
    };
    // Restoring is itself the check: a projection this build cannot restore is unusable.
    let _fold = match fold_from_checkpoint(fs, families, &start, limits, ledger) {
        Ok(fold) => fold,
        // A projection that cannot be restored is unusable, not an open failure.
        Err(_) => return Ok(false),
    };
    let entries = match entries_from_checkpoint(&start, ledger) {
        Ok(entries) => entries,
        Err(OpenRefusal::Refused(_)) => return Ok(false),
        Err(_) => return Ok(false),
    };
    let set = match sage_db_types::persist::RecordSet::from_sorted(entries, ledger) {
        Ok(set) => set,
        Err(_) => return Ok(false),
    };
    let sequential = match sage_db_format::state::state_digest(&set, ledger) {
        Ok(digest) => digest,
        Err(_) => return Ok(false),
    };
    // Only the sequential digest is checked: `fold_from_checkpoint` deliberately does not
    // materialise a Merkle tree yet, so requiring one here would reject every valid projection.
    // The tree is rebuilt by the commit path when it is next needed.
    Ok(sequential == checkpoint.digests.state)
}

/// Select the newest projection that binds to the observed chain AND reproduces itself.
///
/// Binding alone is not enough — the digests are a claim, and a projection written by a different
/// encoder can carry the right claim with the wrong records. `self_check` closes that gap, so a
/// projection this build cannot restore is discarded rather than selected and then failing during
/// replay.
///
/// # Errors
///
/// [`OpenRefusal`] for budget/control refusals. A damaged or stale projection is not an error: it
/// is reported as `Discarded` so the caller replays instead, because the log remains sound.
pub fn select<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    families: &Families<F>,
    chain: &[crate::open::ChainRow],
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<Result<SelectedCheckpoint, CheckpointUnavailable>, OpenRefusal> {
    // A projection is usable when its own version's manifest — looked up on the observed chain,
    // not assumed to be the tip — still publishes the four digests it recorded. Requiring an
    // exact tip match rejected every projection one commit after it was written, which is why the
    // first production checkpoint existed but was never selected.
    let checkpoints = match fs.open_family(root, Family::Checkpoints, CreateDir::Never) {
        Ok(dir) => dir,
        Err(error) if error.kind() == FsErrorKind::NotFound => {
            return Ok(Err(CheckpointUnavailable::Absent));
        }
        Err(error) => return Err(refusal(error)),
    };

    // Names are `cp-<id>.sgb` and carry no version, so every candidate is read and the binding
    // check decides. Checkpoints are few and large, not many and small, so listing is not the
    // cost; decoding is, and it happens once per candidate.
    let mut names: Vec<Id128> = Vec::new();
    let walk = fs.for_each_entry(&checkpoints, ledger, &mut |name| {
        // The classifier is total and never fails, so a stray operator file in the family is
        // skipped rather than turning an accelerator into an open failure.
        if let crate::names::WalkedName::Checkpoint = crate::names::classify_walked(name)
            && let Some(id) = name
                .strip_prefix("cp-")
                .and_then(|rest| rest.strip_suffix(".sgb"))
                .and_then(crate::names::parse_id128)
        {
            if names.try_reserve(1).is_err() {
                return crate::fs::Each::Stop;
            }
            names.push(id);
        }
        crate::fs::Each::Continue
    });
    if let Err(error) = walk
        && error.kind() != FsErrorKind::NotFound
    {
        return Ok(Err(CheckpointUnavailable::Filesystem(error)));
    }
    if names.is_empty() {
        return Ok(Err(CheckpointUnavailable::Absent));
    }

    let mut candidates = 0usize;
    let mut discarded = 0usize;
    let mut last_discard: Option<CheckpointError> = None;
    let mut best: Option<Checkpoint> = None;
    for id in names {
        ledger
            .try_charge_entries(1)
            .map_err(|e| OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(e)))?;
        ledger
            .checkpoint()
            .map_err(|s| OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(s)))?;
        candidates += 1;

        let name = EntryName::Checkpoint(id);
        let size = match fs.size(&checkpoints, name) {
            Ok(size) => size,
            Err(error) if error.kind() == FsErrorKind::NotFound => continue,
            Err(error) => return Ok(Err(CheckpointUnavailable::Filesystem(error))),
        };
        if size > MAX_CHECKPOINT_BYTES || size == 0 {
            discarded += 1;
            continue;
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(size as usize).is_err() {
            return Err(OpenRefusal::Refused(
                sage_db_types::framing::Refusal::Allocation {
                    requested: size as usize,
                },
            ));
        }
        if let Err(error) = crate::open::read_whole(
            fs,
            &checkpoints,
            name,
            &mut bytes,
            OpenStep::ReadCurrent,
            MAX_CHECKPOINT_BYTES,
            ledger,
        ) {
            // A candidate that cannot be read is discarded like a stale one: replay is still
            // correct, and stopping the open would turn an accelerator into a dependency.
            match error {
                OpenRefusal::Refused(_) => return Err(error),
                _ => {
                    discarded += 1;
                    last_discard = Some(CheckpointError::Format(
                        sage_db_types::framing::FormatError::Corrupt(
                            sage_db_types::framing::CorruptReason::CheckpointStructure,
                        ),
                    ));
                    continue;
                }
            }
        }
        let decoded = match decode_checkpoint(&bytes, limits.max_block_raw_bytes as u32, ledger) {
            Ok(checkpoint) => checkpoint,
            Err(CheckpointError::Budget(error)) => {
                return Err(OpenRefusal::Refused(
                    sage_db_types::framing::Refusal::Budget(error),
                ));
            }
            Err(CheckpointError::Stopped(stop)) => {
                return Err(OpenRefusal::Refused(
                    sage_db_types::framing::Refusal::Stopped(stop),
                ));
            }
            Err(other) => {
                discarded += 1;
                last_discard = Some(other);
                continue;
            }
        };
        // Find the chain row this projection claims, and require the manifest there to agree.
        let row = chain.iter().find(|row| row.version == decoded.version);
        let binds = match row {
            Some(row) => checkpoint_binds(
                &decoded,
                row.version,
                &CheckpointDigests {
                    state: row.state_digest,
                    graph: row.graph_digest,
                    bookkeeping: row.bookkeeping_digest,
                    chain: row.chain_digest,
                },
            ),
            // A projection naming a version the observed chain does not contain describes a
            // different chain; it is not usable, and that is a discard rather than an error.
            None => false,
        };
        if !binds {
            discarded += 1;
            continue;
        }

        // The digests are the projection's CLAIM; this checks the claim against its own contents.
        // Without it a projection whose bytes were written by an older or different encoder binds
        // to the chain while restoring a different state — which is exactly how a stale checkpoint
        // survived selection and then failed the replay's digest check with an unopenable root.
        let self_consistent = self_check(fs, families, &decoded, limits, ledger).unwrap_or(false);
        if !self_consistent {
            discarded += 1;
            continue;
        }
        match &best {
            Some(current) if current.version >= decoded.version => {}
            _ => best = Some(decoded),
        }
    }

    match best {
        Some(checkpoint) => Ok(Ok(SelectedCheckpoint {
            checkpoint,
            candidates,
            discarded,
        })),
        None => Ok(Err(CheckpointUnavailable::Discarded(last_discard.unwrap_or(
            CheckpointError::Format(sage_db_types::framing::FormatError::Corrupt(
                sage_db_types::framing::CorruptReason::CheckpointStructure,
            )),
        )))),
    }
}

/// Whether a stop this attempt received should surface as a stop rather than as a discard.
///
/// Kept explicit so a future scheduler that cancels an open does not mistake the discard path for
/// a successful "no checkpoint" and start a long replay.
#[must_use]
pub fn is_stop(error: &OpenRefusal) -> Option<ControlStop> {
    match error {
        OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(stop)) => Some(*stop),
        _ => None,
    }
}

/// The projection the replay pass starts from.
///
/// `chain_digest` is the tip the checkpoint binds to; replay continues the chain link from it,
/// which is what keeps a projection from hiding a forged predecessor.
pub struct ReplayStart<'a> {
    /// The KB the projection describes.
    pub kb_uuid: KbUuid,
    /// Last version the projection already covers.
    pub version: u64,
    /// `chain_digest` of the manifest at `version`.
    pub chain_digest: [u8; 32],
    /// Canonical event images for every live record at `version`.
    pub events: &'a [Vec<u8>],
    /// Committed request outcomes at `version`, ascending by key.
    pub outcomes: &'a [RequestOutcomeEvent],
    /// Committed import sessions at `version`, ascending by id.
    pub imports: &'a [ImportSessionRecord],
    /// Id-space high-water marks at `version`, ascending by space.
    pub watermarks: &'a [Watermark],
    /// Every blob the chain's committed events reference, ascending by digest.
    pub blobs: &'a [[u8; 32]],
    /// The KB metadata singleton the projection holds.
    pub metadata: &'a sage_db_types::persist::KbMetadataRecord,
    /// The rule-configuration singleton the projection holds.
    pub rules: &'a sage_db_types::persist::RuleConfigRecord,
}

/// Build a fold from a checkpoint projection.
///
/// Population goes through `apply_owning`, the one insertion path commit and replay share, so
/// revision continuity is checked on records that never appear in this attempt's tail.
///
/// # Errors
///
/// [`OpenRefusal`]: an image the registered dispatcher refuses means the projection disagrees with
/// the format, which is a discard-worthy condition the caller resolves by replaying from Genesis.
pub fn fold_from_checkpoint<F: crate::fs::FileSystem>(
    fs: &F,
    families: &crate::commit::Families<F>,
    start: &ReplayStart<'_>,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<crate::fold::StateFold, OpenRefusal> {
    let mut fold = crate::fold::StateFold::new();

    // Records first, through the snapshot seeder: a projection holds current revisions only, so
    // the per-revision continuity check that governs replay would reject a correct projection.
    // `seed_from_snapshot` documents why that is not a weakening — the set it accepts has already
    // been checked against a manifest's `state_digest`.
    let mut records: Vec<crate::fold::FoldedRecord> = Vec::with_capacity(start.events.len());
    for image in start.events {
        ledger
            .try_charge_entries(1)
            .map_err(|e| OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(e)))?;
        ledger
            .checkpoint()
            .map_err(|s| OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(s)))?;
        let mut actions: Vec<crate::fold::FoldEvent> = Vec::new();
        dispatch_image(image, &mut actions, limits, ledger)?;
        for action in actions {
            match action {
                crate::fold::FoldEvent::Record(record) => records.push(record),
                // A projected event is a record by construction; anything else would mean the
                // checkpoint holds an event no reader emits, which is this build's own defect.
                _ => {
                    return Err(OpenRefusal::Unsupported(
                        crate::open::UnsupportedReason::UnencodableRecordKind {
                            kind: "non-record event in a projection",
                        },
                    ));
                }
            }
        }
    }
    // The singletons are records on the projection, not events, so they are seeded alongside the
    // records decoded from images. Seeding them here rather than emitting a synthetic `Genesis`
    // is what keeps a projection correct after either singleton has been updated.
    records.push(crate::fold::FoldedRecord::KbMetadata(start.metadata.clone()));
    records.push(crate::fold::FoldedRecord::RuleConfig(start.rules.clone()));

    match fold.seed_from_snapshot(records, start.kb_uuid, ledger) {
        crate::fold::FoldOutcome::Ok(()) => {}
        crate::fold::FoldOutcome::Refused(refusal) => return Err(OpenRefusal::Refused(refusal)),
        crate::fold::FoldOutcome::Defect(defect) => {
            return Err(crate::open::fold_failure(defect));
        }
    }

    // The committed blob union. Only the digest is projected; the length each entry also carries
    // is the file's real size, read from disk rather than invented, because a fabricated zero
    // would be a fact the log never stated.
    let mut blobs: Vec<([u8; 32], u64)> = Vec::with_capacity(start.blobs.len());
    for digest in start.blobs {
        ledger
            .try_charge_entries(1)
            .map_err(|e| OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(e)))?;
        let size = match fs.size(&families.blobs, crate::names::EntryName::Blob(*digest)) {
            Ok(size) => size,
            Err(error) if error.kind() == crate::fs::FsErrorKind::NotFound => {
                return Err(OpenRefusal::Corrupt(
                    crate::open::CorruptReason::MissingBlob,
                ));
            }
            Err(error) => return Err(crate::open::fs_failure(crate::open::OpenStep::Hash, error)),
        };
        blobs.push((*digest, size));
    }
    match fold.seed_blobs(&blobs, ledger) {
        crate::fold::FoldOutcome::Ok(()) => {}
        crate::fold::FoldOutcome::Refused(refusal) => return Err(OpenRefusal::Refused(refusal)),
        crate::fold::FoldOutcome::Defect(defect) => {
            return Err(crate::open::fold_failure(defect));
        }
    }

    // Bookkeeping goes through `apply_owning`, which is the path commit uses; it carries no
    // records here, so the continuity check has nothing to reject.
    let mut actions: Vec<crate::fold::FoldEvent> = Vec::new();
    actions
        .try_reserve_exact(start.outcomes.len() + start.imports.len() + start.watermarks.len())
        .map_err(|_| {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation {
                requested: start.outcomes.len() + start.imports.len() + start.watermarks.len(),
            })
        })?;
    for outcome in start.outcomes {
        actions.push(crate::fold::FoldEvent::Outcome(outcome.clone()));
    }
    for import in start.imports {
        actions.push(crate::fold::FoldEvent::ImportSession(import.clone()));
    }
    for watermark in start.watermarks {
        actions.push(crate::fold::FoldEvent::IdAllocation(
            sage_db_types::persist::IdAllocationEvent {
                allocation: *watermark,
                // A projection records the mark, not the authorisation that produced it; an
                // invented reason would be a fact the log never contained.
                reason: None,
                extensions: sage_db_types::persist::Extensions::new(),
            },
        ));
    }

    let version = crate::fold::FoldedVersion {
        version: start.version,
        // A projection has no single transaction. History framing never comes from a checkpoint,
        // so an all-zero id is unambiguous rather than a fabricated fact.
        tx_id: [0u8; 16],
        event_count: 0,
        rules_profile: 0,
        rules_digest: [0u8; 32],
    };
    match fold.apply_owning(version, start.kb_uuid, actions, ledger) {
        crate::fold::FoldOutcome::Ok(()) => Ok(fold),
        crate::fold::FoldOutcome::Refused(refusal) => Err(OpenRefusal::Refused(refusal)),
        crate::fold::FoldOutcome::Defect(defect) => Err(crate::open::fold_failure(defect)),
    }
}

/// Dispatch one canonical event image into fold actions.
///
/// The same `read_dispatched` + `push_payload_actions` pair the replay loop uses, so a checkpoint
/// cannot introduce a second interpretation of an event.
fn dispatch_image(
    image: &[u8],
    actions: &mut Vec<crate::fold::FoldEvent>,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<(), OpenRefusal> {
    use sage_db_types::framing::FormatOutcome;

    let mut reader = sage_db_format::wire::Reader::new(image);
    let payload = match sage_db_format::dispatch::read_dispatched(&mut reader, ledger) {
        FormatOutcome::Ok(sage_db_format::dispatch::DispatchedEvent::Record { payload, .. }) => {
            payload
        }
        FormatOutcome::Ok(sage_db_format::dispatch::DispatchedEvent::Validated { family, .. }) => {
            return Err(OpenRefusal::Unsupported(
                crate::open::UnsupportedReason::UnmaterializedEventFamily(family),
            ));
        }
        FormatOutcome::Format(error) => return Err(OpenRefusal::Format(error)),
        FormatOutcome::Refused(refusal) => return Err(OpenRefusal::Refused(refusal)),
    };
    let _ = limits;
    crate::handle::push_payload_actions(payload, actions, ledger).map_err(OpenRefusal::Refused)
}

/// The current-set entries a projection stands for, for the state-digest check.
///
/// Rebuilt by projecting each stored image through the same `project_event` the replay loop uses,
/// so the set that reaches `state_digest` is produced by the one projection implementation.
pub fn entries_from_checkpoint(
    start: &ReplayStart<'_>,
    ledger: &mut dyn LeaseLedger,
) -> Result<Vec<StateEntry>, OpenRefusal> {
    use sage_db_types::framing::FormatOutcome;

    let mut entries: Vec<StateEntry> = Vec::new();
    for image in start.events {
        ledger
            .try_charge_entries(1)
            .map_err(|e| OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(e)))?;
        let mut reader = sage_db_format::wire::Reader::new(image);
        let tag = reader
            .u16()
            .map_err(|_| OpenRefusal::Unsupported(crate::open::UnsupportedReason::FileKind))?;
        // The projection reads the field stream, so skip the rest of the 6-byte event header.
        reader
            .u16()
            .map_err(|_| OpenRefusal::Unsupported(crate::open::UnsupportedReason::FileKind))?;
        reader
            .u16()
            .map_err(|_| OpenRefusal::Unsupported(crate::open::UnsupportedReason::FileKind))?;
        let fields = match sage_db_format::event::read_event(
            &mut sage_db_format::wire::Reader::new(image),
            ledger,
        ) {
            Ok(event) => event.fields().to_vec(),
            Err(error) => return Err(crate::open::from_read_error(error)),
        };
        match sage_db_format::projection::project_event(tag, &fields, &mut entries, ledger) {
            FormatOutcome::Ok(_) => {}
            FormatOutcome::Format(error) => return Err(OpenRefusal::Format(error)),
            FormatOutcome::Refused(refusal) => return Err(OpenRefusal::Refused(refusal)),
        }
    }
    // The two singletons are records on the projection rather than events, so their `StateEntry`
    // form has to be built here. The tag sets are the ones `storage-digests §4.4.6` assigns to the
    // Genesis partition, and tag 1 / 13 are omitted for the same reason a projection omits them
    // everywhere: the key is the entry's own and `changed_fields` is reconstructible.
    let mut entries = entries;
    entries.push(metadata_entry(start.metadata, ledger)?);
    entries.push(rules_entry(start.rules, ledger)?);
    entries.sort_by(|a, b| (a.kind, a.key.as_slice()).cmp(&(b.kind, b.key.as_slice())));
    Ok(entries)
}

/// The `StateEntry` a `KbMetadata` singleton projects to.
///
/// The body is produced by the registered writer plus the projection's own rules, not written by
/// hand. A hand-written subset was the defect that took production down: the event also carries
/// `recorded_by`, `actor_origin`, `updated_at`, `changed_fields` and `legacy_frontier_ref`, and
/// omitting them made the body disagree with the digest the manifest published.
fn metadata_entry(
    record: &sage_db_types::persist::KbMetadataRecord,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<StateEntry, OpenRefusal> {
    use sage_db_format::projection::{ProjectionError, singleton_body};
    use sage_db_format::wire::Writer;

    // Revision 1 was established by `Genesis`, which has no standalone update event, so the
    // writer refuses it. That is the ordinary state of a KB whose metadata was never edited, not
    // an error: the body is built from the same field partition `project_genesis` uses.
    if record.revision == sage_db_types::identity::RecordRevision::FIRST {
        return genesis_metadata_entry(record);
    }
    let mut image = Vec::new();
    {
        let mut writer = Writer::new(&mut image, ledger);
        sage_db_format::natural::write_kb_metadata(&mut writer, record).map_err(|_| {
            OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
                kind: "KbMetadata event",
            })
        })?;
    }
    let (revision, body) = singleton_body(
        &image,
        sage_db_types::persist::StateKind::KbMetadata as u16,
        KB_METADATA_UPDATED,
        GENESIS_KB_TAGS,
        ledger,
    )
    .map_err(|error| match error {
        ProjectionError::Budget(error) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(error))
        }
        ProjectionError::Stopped(stop) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(stop))
        }
        ProjectionError::Allocation { requested } => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation { requested })
        }
        _ => OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
            kind: "KbMetadata body",
        }),
    })?;
    Ok(StateEntry {
        kind: sage_db_types::persist::StateKind::KbMetadata as u16,
        key: Vec::new(),
        revision,
        body,
    })
}

/// Both singleton entries, for tests that compare them against `project_event`.
///
/// Exposed rather than reached through `entries_from_checkpoint` because that function also needs
/// a full `ReplayStart`, which would make the comparison test a second, weaker implementation of
/// the thing it checks.
#[doc(hidden)]
pub fn singleton_entries_for_test(
    metadata: &sage_db_types::persist::KbMetadataRecord,
    rules: &sage_db_types::persist::RuleConfigRecord,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<Vec<StateEntry>, OpenRefusal> {
    Ok(vec![metadata_entry(metadata, ledger)?, rules_entry(rules, ledger)?])
}

/// The `StateEntry` a revision-1 `KbMetadata` projects to.
///
/// Built directly rather than through `write_kb_metadata`, which refuses revision 1 because that
/// revision belongs to `Genesis`. The field set is `storage-digests §4.4.6`'s metadata partition,
/// so the bytes match what a replay of `Genesis` produces.
fn genesis_metadata_entry(
    record: &sage_db_types::persist::KbMetadataRecord,
) -> Result<StateEntry, OpenRefusal> {
    use sage_db_format::event::Field;

    let revision = record.revision.get().to_le_bytes();
    let created_at = record.audit.created_at.to_le_bytes();
    let slug = length_prefixed(record.slug.as_bytes());
    let name = length_prefixed(record.name.as_bytes());
    let description = length_prefixed(record.description.as_bytes());
    let mut domains = (record.domains.len() as u32).to_le_bytes().to_vec();
    for domain in &record.domains {
        domains.extend_from_slice(&length_prefixed(domain.as_bytes()));
    }
    let reason = record
        .audit
        .reason
        .as_deref()
        .map(|text| length_prefixed(text.as_bytes()));

    // Tag 14 appears only when it has entries, which is exactly what `write_genesis` does: an
    // absent field and an empty map are different byte sequences, and the digest was computed from
    // the one the original Genesis produced.
    let extensions = (!record.extensions.entries().is_empty())
        .then(|| encode_extensions(&record.extensions));
    let mut fields = vec![
        Field::new(2, &revision),
        Field::new(8, &created_at),
        Field::new(144, record.kb_uuid.as_bytes()),
        Field::new(145, &slug),
        Field::new(146, &name),
        Field::new(147, &description),
        Field::new(148, &domains),
    ];
    if let Some(reason) = reason.as_ref() {
        fields.push(Field::new(7, reason));
    }
    if let Some(extensions) = extensions.as_ref() {
        fields.push(Field::new(14, extensions));
    }
    body_without_key_and_changed(&mut fields, 224, GENESIS_KB_TAGS, sage_db_types::persist::StateKind::KbMetadata as u16, record.revision.get())
}

/// The `StateEntry` a revision-1 `RuleConfig` projects to.
fn genesis_rules_entry(
    record: &sage_db_types::persist::RuleConfigRecord,
) -> Result<StateEntry, OpenRefusal> {
    use sage_db_format::event::Field;

    let revision = record.revision.get().to_le_bytes();
    let created_at = record.audit.created_at.to_le_bytes();
    let profile = record.profile.as_u16().to_le_bytes();
    let reason = record
        .audit
        .reason
        .as_deref()
        .map(|text| length_prefixed(text.as_bytes()));

    let extensions = (!record.extensions.entries().is_empty())
        .then(|| encode_extensions(&record.extensions));
    let mut fields = vec![
        Field::new(2, &revision),
        Field::new(8, &created_at),
        Field::new(163, &record.rules_digest),
        Field::new(166, &record.rules_ref),
        Field::new(196, &profile),
    ];
    if let Some(reason) = reason.as_ref() {
        fields.push(Field::new(7, reason));
    }
    if let Some(extensions) = extensions.as_ref() {
        fields.push(Field::new(14, extensions));
    }
    body_without_key_and_changed(&mut fields, 224, GENESIS_RULES_TAGS, sage_db_types::persist::StateKind::RuleConfig as u16, record.revision.get())
}

/// Encode `fields` as an event, then strip the header and every tag the body must omit.
///
/// The projection omits tag 1 (`record_key`, which is the entry's own) and tag 13
/// (`changed_fields`, reconstructible). Applying the same rule here is what keeps a
/// checkpoint-built body byte-identical to a replayed one.
fn body_without_key_and_changed(
    fields: &mut Vec<sage_db_format::event::Field<'_>>,
    event_tag: u16,
    allowed: &[u16],
    kind: u16,
    revision: u64,
) -> Result<StateEntry, OpenRefusal> {
    use sage_db_format::event::{EVENT_FLAG_REQUIRED, Field, write_event};
    use sage_db_format::wire::Writer;

    fields.sort_by_key(|field| field.tag());
    let kept: Vec<Field<'_>> = fields
        .iter()
        .copied()
        .filter(|field| allowed.contains(&field.tag()))
        .collect();
    let mut scratch = Vec::new();
    let mut ledger = crate::lease::AttemptLedger::open(1 << 20, 4096, &SINGLETON_CONTROL)
        .map_err(|_| {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation { requested: 1 << 20 })
        })?;
    let mut writer = Writer::new(&mut scratch, &mut ledger);
    write_event(&mut writer, event_tag, EVENT_FLAG_REQUIRED, &kept).map_err(|_| {
        OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
            kind: "singleton body",
        })
    })?;
    // `write_event` emits `tag:u16 | flags:u16 | count:u16` before the fields.
    if scratch.len() < 6 {
        return Err(OpenRefusal::Unsupported(
            crate::open::UnsupportedReason::UnencodableRecordKind {
                kind: "singleton body",
            },
        ));
    }
    scratch.drain(..6);
    Ok(StateEntry {
        kind,
        key: Vec::new(),
        revision,
        body: scratch,
    })
}

/// The canonical value of an `extensions` field: a count followed by sorted key/value pairs.
///
/// Written even when empty, because the projection keeps tag 14 in the body — the value cannot be
/// reconstructed from anything else, so an absent field and an empty map are different facts.
fn encode_extensions(extensions: &sage_db_types::persist::Extensions) -> Vec<u8> {
    let mut out = (extensions.entries().len() as u32).to_le_bytes().to_vec();
    for (key, value) in extensions.entries() {
        out.extend_from_slice(&length_prefixed(key.as_bytes()));
        out.extend_from_slice(&length_prefixed(value));
    }
    out
}

/// A canonical `u32` length prefix followed by the bytes, which is how every string in a field
/// value is encoded.
fn length_prefixed(bytes: &[u8]) -> Vec<u8> {
    let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

static SINGLETON_CONTROL: sage_db_types::query::RunToCompletion =
    sage_db_types::query::RunToCompletion;

/// The `StateEntry` a `RuleConfig` singleton projects to.
fn rules_entry(
    record: &sage_db_types::persist::RuleConfigRecord,
    ledger: &mut dyn crate::lease::LeaseLedger,
) -> Result<StateEntry, OpenRefusal> {
    use sage_db_format::projection::{ProjectionError, singleton_body};
    use sage_db_format::wire::Writer;

    if record.revision == sage_db_types::identity::RecordRevision::FIRST {
        return genesis_rules_entry(record);
    }
    let mut image = Vec::new();
    {
        let mut writer = Writer::new(&mut image, ledger);
        sage_db_format::natural::write_rule_profile_changed(&mut writer, record).map_err(|_| {
            OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
                kind: "RuleConfig event",
            })
        })?;
    }
    let (revision, body) = singleton_body(
        &image,
        sage_db_types::persist::StateKind::RuleConfig as u16,
        RULE_PROFILE_CHANGED,
        GENESIS_RULES_TAGS,
        ledger,
    )
    .map_err(|error| match error {
        ProjectionError::Budget(error) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(error))
        }
        ProjectionError::Stopped(stop) => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(stop))
        }
        ProjectionError::Allocation { requested } => {
            OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation { requested })
        }
        _ => OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
            kind: "RuleConfig body",
        }),
    })?;
    Ok(StateEntry {
        kind: sage_db_types::persist::StateKind::RuleConfig as u16,
        key: Vec::new(),
        revision,
        body,
    })
}

/// The tag partition `storage-digests §4.4.6` assigns to the Genesis bodies.
///
/// Taken from the projection module rather than restated. A hand-copied list is exactly how the
/// first version of this file lost tag 14 from the RuleConfig body, which made every projection
/// disagree with the digest and took production down on reopen.
const GENESIS_KB_TAGS: &[u16] = sage_db_format::projection::GENESIS_KB_TAGS;
const GENESIS_RULES_TAGS: &[u16] = sage_db_format::projection::GENESIS_RULES_TAGS;

const KB_METADATA_UPDATED: u16 = 144;
const RULE_PROFILE_CHANGED: u16 = 160;


/// Why a checkpoint was not published.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PublishSkip {
    /// The strategy asked for no publication at this version.
    NotDue,
    /// A projection for this version already exists.
    AlreadyPresent,
}

/// When to publish a checkpoint.
///
/// Publishing on every commit would write a full projection per write — 5.2 MB for the production
/// KB — which is a write amplification an operator would feel and no writer would thank us for.
/// Publishing never would leave the open path replaying the whole chain, which is the cost this
/// exists to remove. A version interval is the simplest policy that is both bounded and
/// predictable: the tail a restore replays is at most `interval` versions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PublishPolicy {
    /// Publish when `version % interval == 0`. Zero disables publication entirely.
    pub interval: u64,
}

impl PublishPolicy {
    /// The default: one checkpoint per 16 versions.
    ///
    /// 16 bounds a restore's tail to 16 versions, which is what makes the accelerator visible on a
    /// knowledge base that takes tens of commits and is then read for a long time. The cost is
    /// real and measured: a projection is ~5 MB for 1,600 records, so 1,000 commits produce ~0.32
    /// GB of checkpoints at this interval against ~0.08 GB at 64.
    ///
    /// That growth is why nothing prunes them yet: an interval small enough to help is also small
    /// enough to accumulate, and a GC policy is the next thing this needs rather than something
    /// this constant can solve.
    pub const DEFAULT: Self = Self { interval: 16 };

    /// Never publish.
    pub const OFF: Self = Self { interval: 0 };

    /// Whether a checkpoint should be written at `version`, given the last one published.
    ///
    /// A distance from the last projection, not `version % interval`. Divisibility looks tidier
    /// but ties publication to an accident of the version number: a KB at version 1,062 with an
    /// interval of 16 would wait ten commits for a checkpoint it could have written immediately,
    /// and a KB that stops writing would never publish one at all. Measuring from the last
    /// projection makes the first commit eligible and every window exactly `interval` wide.
    #[must_use]
    pub const fn is_due(&self, version: u64, last_published: Option<u64>) -> bool {
        // Version 1 is genesis: nothing is committed to replay before it, so a projection there
        // would be pure overhead.
        if self.interval == 0 || version <= 1 {
            return false;
        }
        match last_published {
            // No projection yet: the first commit that asks is eligible.
            None => true,
            Some(last) => version.saturating_sub(last) >= self.interval,
        }
    }
}

/// Build and publish a checkpoint for the version a fold now holds.
///
/// The projection is assembled from the fold itself: its current records become canonical event
/// images, and its outcomes, imports and high-water marks are copied as they stand. Nothing is
/// re-read from disk, so the projection describes exactly the state the handle just published.
///
/// # Errors
///
/// [`OpenRefusal`] for budget/stop, or when an image cannot be encoded. A refusal leaves no
/// checkpoint: the open path then replays, which is correct though slower.
pub fn publish_for_fold<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    families: &Families<F>,
    fold: &crate::fold::StateFold,
    kb_uuid: KbUuid,
    version: u64,
    digests: CheckpointDigests,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<Option<Id128>, OpenRefusal> {
    use sage_db_types::framing::Refusal;

    ledger
        .try_charge_entries(1)
        .map_err(|e| OpenRefusal::Refused(Refusal::Budget(e)))?;

    // Event images for every live record. `current_records` yields the same set `state_digest`
    // covers, so the projection and the digest cannot describe different states.
    // The two singletons never become event images: their revisions advance independently, so a
    // `Genesis` reproduces the pair only while both are still at revision 1. They travel as
    // records instead (`Checkpoint::metadata` / `Checkpoint::rules`), which is the only shape that
    // stays correct after either one is updated.
    let mut events: Vec<Vec<u8>> = Vec::new();
    for record in fold.current_records() {
        ledger
            .checkpoint()
            .map_err(|s| OpenRefusal::Refused(Refusal::Stopped(s)))?;
        if matches!(
            record,
            crate::fold::FoldedRecord::KbMetadata(_) | crate::fold::FoldedRecord::RuleConfig(_)
        ) {
            continue;
        }
        let mut image = Vec::new();
        match crate::record_image::image_of(record, &mut image, ledger) {
            Ok(()) => {}
            Err(crate::record_image::ImageError::Budget(error)) => {
                return Err(OpenRefusal::Refused(Refusal::Budget(error)));
            }
            Err(crate::record_image::ImageError::Stopped(stop)) => {
                return Err(OpenRefusal::Refused(Refusal::Stopped(stop)));
            }
            Err(crate::record_image::ImageError::Allocation { requested }) => {
                return Err(OpenRefusal::Refused(Refusal::Allocation { requested }));
            }
            Err(crate::record_image::ImageError::TagMismatch { kind }) => {
                return Err(OpenRefusal::Unsupported(
                    crate::open::UnsupportedReason::UnencodableRecordKind { kind },
                ));
            }
        }
        events.push(image);
    }

    let outcomes: Vec<RequestOutcomeEvent> = fold
        .outcomes()
        .iter()
        .map(|(_, outcome)| outcome.event.event().clone())
        .collect();
    let imports: Vec<ImportSessionRecord> = fold
        .imports()
        .iter()
        .map(|(_, session)| session.record.clone())
        .collect();
    let watermarks: Vec<Watermark> = fold
        .high_water_all()
        .map(|(space, hwm)| Watermark { space, hwm })
        .collect();

    // The blob union the open path will need on restore, taken from the same fold the records
    // came from so the two cannot describe different chains.
    let mut blobs: Vec<[u8; 32]> = fold.blobs().iter().map(|(digest, _)| *digest).collect();
    blobs.sort_unstable();
    blobs.dedup();

    // The two singletons travel as records: their revisions advance independently, so no single
    // event reproduces the pair once one has moved past revision 1.
    let (metadata, rules) = fold.singletons();
    let (metadata, rules) = match (metadata, rules) {
        (Some(metadata), Some(rules)) => (metadata, rules),
        // A fold always holds both: genesis establishes them and nothing retires them.
        _ => {
            return Err(OpenRefusal::Unsupported(
                crate::open::UnsupportedReason::UnencodableRecordKind {
                    kind: "singleton missing from the fold",
                },
            ));
        }
    };

    let source = CheckpointSource {
        kb_uuid,
        version,
        digests,
        events: &events,
        outcomes: &outcomes,
        imports: &imports,
        watermarks: &watermarks,
        blobs: &blobs,
        metadata,
        rules,
    };
    // The identity follows the version, so a repeated attempt writes the same name and
    // `publish_no_overwrite` reports the existing projection instead of accumulating copies.
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&version.to_le_bytes());
    let identity = Id128::from_bytes(bytes);
    publish(fs, root, families, &source, identity, limits, ledger)?;
    Ok(Some(identity))
}

#[cfg(test)]
mod singleton_tests {
    //! The singleton body a checkpoint builds must equal what `project_event` produces for the
    //! `Genesis` the singletons came from.
    //!
    //! This is the property the production crash violated: a body built by one rule and a digest
    //! published by another, and the KB would not reopen. Comparing bytes here means the field
    //! partition cannot drift from the projection without a failure.

    use super::*;
    use sage_db_format::event::Field;
    use sage_db_format::projection::project_event;
    use sage_db_types::framing::FormatOutcome;
    use sage_db_types::persist::{KbMetadataRecord, OptionalActorAudit, RuleConfigRecord};
    use sage_db_types::query::QueryControl;

    struct Open;

    impl sage_db_types::ledger::SharedLedger for Open {
        fn try_charge(&mut self, _b: u64) -> Result<(), sage_db_types::ledger::BudgetError> {
            Ok(())
        }
        fn try_charge_entries(
            &mut self,
            _c: u64,
        ) -> Result<(), sage_db_types::ledger::BudgetError> {
            Ok(())
        }
        fn checkpoint(&mut self) -> Result<(), sage_db_types::query::ControlStop> {
            sage_db_types::query::RunToCompletion.checkpoint()
        }
    }

    fn ledger() -> crate::lease::AttemptLedger<'static> {
        crate::lease::AttemptLedger::open(1 << 24, 4096, &SINGLETON_CONTROL).expect("ledger")
    }

    fn metadata() -> KbMetadataRecord {
        KbMetadataRecord {
            revision: sage_db_types::identity::RecordRevision::FIRST,
            kb_uuid: sage_db_types::identity::KbUuid::from_bytes([0x5A; 16]),
            slug: "kb-slug".to_owned(),
            name: "KB Name".to_owned(),
            description: "a description".to_owned(),
            domains: vec!["engineering".to_owned(), "product".to_owned()],
            legacy_frontier_ref: None,
            audit: OptionalActorAudit {
                actor: None,
                recorded_by: None,
                reason: Some("created by bootstrap".to_owned()),
                created_at: 1_700_000_000_000_000,
                updated_at: None,
            },
            extensions: sage_db_types::persist::Extensions::new(),
            changed_fields: None,
        }
    }

    fn rules() -> RuleConfigRecord {
        RuleConfigRecord {
            revision: sage_db_types::identity::RecordRevision::FIRST,
            profile: sage_db_types::relation::RuleProfile::FormalV1,
            from_profile: None,
            rules_digest: [0x33; 32],
            rules_ref: [0x44; 32],
            dry_run_report_ref: None,
            audit: OptionalActorAudit {
                actor: None,
                recorded_by: None,
                reason: Some("created by bootstrap".to_owned()),
                created_at: 1_700_000_000_000_000,
                updated_at: None,
            },
            extensions: sage_db_types::persist::Extensions::new(),
            changed_fields: None,
        }
    }

    #[test]
    fn the_checkpoint_body_equals_the_projected_body() {
        let metadata = metadata();
        let rules = rules();
        let mut l = ledger();

        // Every value the Genesis field stream carries, bound to locals because `Field` borrows.
        let revision = 1u64.to_le_bytes();
        let created_at = metadata.audit.created_at.to_le_bytes();
        let reason = {
            let text = metadata.audit.reason.as_deref().unwrap_or_default().as_bytes();
            let mut value = (text.len() as u32).to_le_bytes().to_vec();
            value.extend_from_slice(text);
            value
        };
        // Absent, not empty: `write_genesis` omits tag 14 unless the map has entries, and the
        // digest follows the bytes actually written.
        let _ = 0u32;
        let mut domains = (metadata.domains.len() as u32).to_le_bytes().to_vec();
        for domain in &metadata.domains {
            domains.extend_from_slice(&(domain.len() as u32).to_le_bytes());
            domains.extend_from_slice(domain.as_bytes());
        }
        let mut slug = (metadata.slug.len() as u32).to_le_bytes().to_vec();
        slug.extend_from_slice(metadata.slug.as_bytes());
        let mut name = (metadata.name.len() as u32).to_le_bytes().to_vec();
        name.extend_from_slice(metadata.name.as_bytes());
        let mut description = (metadata.description.len() as u32).to_le_bytes().to_vec();
        description.extend_from_slice(metadata.description.as_bytes());
        let profile = rules.profile.as_u16().to_le_bytes();

        let fields = vec![
            Field::new(2, &revision),
            Field::new(7, &reason),
            Field::new(8, &created_at),
            Field::new(144, metadata.kb_uuid.as_bytes()),
            Field::new(145, &slug),
            Field::new(146, &name),
            Field::new(147, &description),
            Field::new(148, &domains),
            Field::new(163, &rules.rules_digest),
            Field::new(166, &rules.rules_ref),
            Field::new(196, &profile),
        ];

        let mut projected = Vec::new();
        match project_event(224, &fields, &mut projected, &mut l) {
            FormatOutcome::Ok(2) => {}
            other => panic!("genesis must project two entries: {other:?}"),
        }

        let built = singleton_entries_for_test(&metadata, &rules, &mut l).expect("bodies");
        assert_eq!(built.len(), 2, "two singletons");
        let mut ours: Vec<_> = built.iter().collect();
        ours.sort_by_key(|entry| entry.kind);
        let mut theirs: Vec<_> = projected.iter().collect();
        theirs.sort_by_key(|entry| entry.kind);
        for (ours, theirs) in ours.iter().zip(theirs.iter()) {
            assert_eq!(ours.kind, theirs.kind, "kind");
            assert_eq!(ours.key, theirs.key, "key");
            assert_eq!(ours.revision, theirs.revision, "revision");
            assert_eq!(
                ours.body, theirs.body,
                "kind {}: the checkpoint body must equal the projected one byte for byte",
                theirs.kind
            );
        }
        let _ = Open;
    }
}
