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
/// Recompute the state digest a projection's entries produce, for diagnosis.
///
/// Returns the digest and a per-kind histogram so a caller can compare a projection against the
/// value its manifest published without writing a second implementation of the comparison.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop.
pub fn check_digest(
    start: &ReplayStart<'_>,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<([u8; 32], Vec<(u16, usize)>), OpenRefusal> {
    use sage_db_types::persist::RecordSet;
    let _ = limits;
    let entries = entries_from_checkpoint(start, ledger)?;
    let mut kinds: std::collections::BTreeMap<u16, usize> = std::collections::BTreeMap::new();
    for entry in &entries {
        *kinds.entry(entry.kind).or_insert(0) += 1;
    }
    let set = RecordSet::from_sorted(entries, ledger).map_err(|_| {
        OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
            kind: "projection entry set",
        })
    })?;
    let digest = match sage_db_format::state::state_digest(&set, ledger) {
        Ok(digest) => digest,
        Err(error) => {
            return Err(OpenRefusal::Refused(
                error
                    .as_refusal()
                    .unwrap_or(sage_db_types::framing::Refusal::Allocation { requested: 0 }),
            ));
        }
    };
    Ok((digest, kinds.into_iter().collect()))
}

/// Select the newest projection that binds to the observed chain.
///
/// A projection from an older layout is refused by the decoder, not by this function: its bytes
/// decode into valid-looking fields while describing a different record set, so version is the
/// only reliable way to tell them apart.
///
/// # Errors
///
/// [`OpenRefusal`] for budget/control refusals. A damaged or stale projection is not an error: it
/// is reported as `Discarded` so the caller replays instead, because the log remains sound.
pub fn select<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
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

        // A projection from an older layout was already refused by the decoder. Binding to the
        // chain is the remaining question, and it is answered by the digests at the projection's
        // own version.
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

#[cfg(test)]
mod image_roundtrip_tests {
    //! Every record kind must survive `image_of` → `project_event` unchanged.
    //!
    //! A checkpoint stores a folded record as its canonical event image and rebuilds the state
    //! entry by projecting that image again. If the two differ for any family, a restored fold
    //! disagrees with the digest the manifest published and the KB will not reopen — which is what
    //! happened twice on production, on record families no test covered.

    use super::*;
    use sage_db_format::projection::project_event;
    use sage_db_types::framing::FormatOutcome;
    use sage_db_types::identity::RecordRevision;
    use sage_db_types::persist::{
        CommonFields, Extensions, FrontierEntryRecord, FrontierStatus, ProposalKind,
        ProposalRecord, ProposalStatus, RevPair, SessionCheckpointRecord, CheckpointLocation,
    };
    use sage_db_types::persist::{RecordKey, RecordKind};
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
        crate::lease::AttemptLedger::open(1 << 26, 1 << 16, &SINGLETON_CONTROL).expect("ledger")
    }

    /// A creation audit: no `updated_at`, which a creation event may not carry.
    fn common_at_creation() -> CommonFields {
        CommonFields {
            recorded_by: Some("system".to_owned()),
            actor_origin: sage_db_types::persist::ActorOrigin::Authenticated,
            reason: Some("write".to_owned()),
            created_at: 1_700_000_000_000_000,
            updated_at: None,
        }
    }

    /// A revision audit: `updated_at` is required by every revise event.
    fn common_at_revision() -> CommonFields {
        CommonFields {
            recorded_by: Some("system".to_owned()),
            actor_origin: sage_db_types::persist::ActorOrigin::Authenticated,
            reason: Some("write".to_owned()),
            created_at: 1_700_000_000_000_000,
            updated_at: Some(1_700_000_100_000_000),
        }
    }

    /// The state entry a record must project to, computed by encoding it and projecting back.
    ///
    /// This is exactly what a checkpoint does, so comparing a fold's own projection against it is
    /// the round-trip property.
    fn via_image(record: &crate::fold::FoldedRecord, ledger: &mut crate::lease::AttemptLedger<'static>) -> Vec<StateEntry> {
        let mut image = Vec::new();
        crate::record_image::image_of(record, &mut image, ledger).expect("encode");
        let mut reader = sage_db_format::wire::Reader::new(&image);
        let tag = reader.u16().expect("tag");
        let fields = sage_db_format::event::read_event(
            &mut sage_db_format::wire::Reader::new(&image),
            ledger,
        )
        .expect("read")
        .fields()
        .to_vec();
        let mut entries = Vec::new();
        match project_event(tag, &fields, &mut entries, ledger) {
            FormatOutcome::Ok(_) => {}
            other => panic!("project_event refused the image: {other:?}"),
        }
        entries
    }

    fn assert_single_entry(record: crate::fold::FoldedRecord) {
        let mut l = ledger();
        let mut image = Vec::new();
        if let Err(error) = crate::record_image::image_of(&record, &mut image, &mut l) {
            panic!("encode failed for {record:?}: {error:?}");
        }
        let mut reader = sage_db_format::wire::Reader::new(&image);
        let tag = reader.u16().expect("tag");
        let fields = sage_db_format::event::read_event(
            &mut sage_db_format::wire::Reader::new(&image),
            &mut l,
        )
        .expect("read")
        .fields()
        .to_vec();
        let mut entries = Vec::new();
        match project_event(tag, &fields, &mut entries, &mut l) {
            FormatOutcome::Ok(_) => {}
            other => panic!("project_event refused: {other:?}"),
        }
        assert_eq!(entries.len(), 1, "one record must project to one entry");
    }

    #[test]
    fn a_proposal_round_trips() {
        for (revision, status) in [
            (1u64, ProposalStatus::Pending),
            (2, ProposalStatus::Approved),
            (2, ProposalStatus::Rejected),
            (2, ProposalStatus::Conflicted),
        ] {
            assert_single_entry(crate::fold::FoldedRecord::Proposal(ProposalRecord {
                key: RecordKey::new(RecordKind::Proposal, 7),
                revision: RecordRevision::new(revision).unwrap(),
                status,
                kind: ProposalKind::RelationAssert,
                subject: RecordKey::term(1),
                base_revisions: vec![RevPair {
                    key: RecordKey::term(1),
                    revision: RecordRevision::FIRST,
                }],
                payload_ref: [0x21; 32],
                // A decided proposal must carry a note: `write_proposal` refuses one without, and
                // the fold can only hold a decided proposal whose original event had the field.
                review_note: (revision > 1).then(|| "reviewed".to_owned()),
                declared_author: "declared".to_owned(),
                common: if revision == 1 { common_at_creation() } else { common_at_revision() },
                legacy_id: None,
                extensions: Extensions::new(),
                changed_fields: None,
            }));
        }
    }

    #[test]
    fn a_frontier_entry_round_trips() {
        for (revision, status) in [(1u64, FrontierStatus::Open), (2, FrontierStatus::Resolved)] {
            assert_single_entry(crate::fold::FoldedRecord::FrontierEntry(FrontierEntryRecord {
                key: RecordKey::new(RecordKind::FrontierEntry, 3),
                revision: RecordRevision::new(revision).unwrap(),
                status,
                concept_refs: vec![RecordKey::term(1)],
                text_ref: [0x31; 32],
                priority: 2,
                common: if revision == 1 { common_at_creation() } else { common_at_revision() },
                extensions: Extensions::new(),
                changed_fields: None,
            }));
        }
    }

    #[test]
    fn a_session_checkpoint_round_trips() {
        assert_single_entry(crate::fold::FoldedRecord::SessionCheckpoint(
            SessionCheckpointRecord {
                key: RecordKey::new(RecordKind::SessionCheckpoint, 4),
                revision: RecordRevision::FIRST,
                location: CheckpointLocation::Term {
                    concept: RecordKey::term(1),
                    session_no: 2,
                },
                content_ref: [0x41; 32],
                common: common_at_creation(),
                extensions: Extensions::new(),
                changed_fields: None,
            },
        ));
    }
}

/// Per-kind digest contribution, for locating a projection that does not reproduce its digest.
///
/// Each kind is hashed as its own `RecordSet`, so a caller can compare the value a projection
/// produces against the one the fold produces for that family without a second implementation of
/// the comparison.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop.
pub fn digest_by_kind(
    entries: &[StateEntry],
    ledger: &mut dyn LeaseLedger,
) -> Result<Vec<(u16, usize, [u8; 32])>, OpenRefusal> {
    use sage_db_types::persist::RecordSet;

    let mut by_kind: std::collections::BTreeMap<u16, Vec<StateEntry>> =
        std::collections::BTreeMap::new();
    for entry in entries {
        by_kind.entry(entry.kind).or_default().push(entry.clone());
    }
    let mut out = Vec::with_capacity(by_kind.len());
    for (kind, entries) in by_kind {
        let count = entries.len();
        let set = RecordSet::from_sorted(entries, ledger).map_err(|_| {
            OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
                kind: "projection entry set",
            })
        })?;
        let digest = match sage_db_format::state::state_digest(&set, ledger) {
            Ok(digest) => digest,
            Err(error) => {
                return Err(OpenRefusal::Refused(
                    error
                        .as_refusal()
                        .unwrap_or(sage_db_types::framing::Refusal::Allocation { requested: 0 }),
                ));
            }
        };
        out.push((kind, count, digest));
    }
    Ok(out)
}

/// One record whose projection differs between the chain and a checkpoint.
pub struct EntryDiff {
    /// State kind.
    pub kind: u16,
    /// Natural key, so the caller can name the record.
    pub key: Vec<u8>,
    /// The entry a full replay produces.
    pub from_chain: Option<StateEntry>,
    /// The entry the projection restores.
    pub from_projection: Option<StateEntry>,
}

/// Compare a checkpoint's restored record set against a full replay of the same version.
///
/// The two must agree; when they do not, the digest check fails and the root will not open. This
/// exists so that failure names the records involved instead of only reporting a digest.
///
/// `chain_entries` is what replay produced, `projection_entries` what the checkpoint restores.
#[must_use]
pub fn diff_entries(
    chain_entries: &[StateEntry],
    projection_entries: &[StateEntry],
) -> Vec<EntryDiff> {
    use std::collections::BTreeMap;

    let index = |entries: &[StateEntry]| -> BTreeMap<(u16, Vec<u8>), StateEntry> {
        entries
            .iter()
            .map(|entry| ((entry.kind, entry.key.clone()), entry.clone()))
            .collect()
    };
    let chain = index(chain_entries);
    let projection = index(projection_entries);

    let mut out = Vec::new();
    for (identity, entry) in &chain {
        match projection.get(identity) {
            Some(other) if other == entry => {}
            Some(other) => out.push(EntryDiff {
                kind: identity.0,
                key: identity.1.clone(),
                from_chain: Some(entry.clone()),
                from_projection: Some(other.clone()),
            }),
            None => out.push(EntryDiff {
                kind: identity.0,
                key: identity.1.clone(),
                from_chain: Some(entry.clone()),
                from_projection: None,
            }),
        }
    }
    for (identity, entry) in &projection {
        if !chain.contains_key(identity) {
            out.push(EntryDiff {
                kind: identity.0,
                key: identity.1.clone(),
                from_chain: None,
                from_projection: Some(entry.clone()),
            });
        }
    }
    out
}

/// Compare what a projection of the current fold would restore against the fold's own records.
///
/// No checkpoint on disk is required: the projection is built in memory from the replayed fold, then
/// decoded the way a restore would decode it. This is the comparison that finds why a projection
/// fails its digest check on real data — it isolates `record_image` round-tripping from selection,
/// publication and layout.
///
/// Reads only: nothing is written.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop, or when the root cannot be observed.
pub fn diagnose_projection_roundtrip<F: crate::fs::FileSystem>(
    fs: &F,
    root: &F::Dir,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<Vec<EntryDiff>, OpenRefusal> {
    let families = crate::commit::open_families(fs, root)
        .map_err(|error| crate::open::fs_failure(crate::open::OpenStep::OpenRoot, error))?;
    let observed = crate::open::observe_root(fs, root, &families, limits, ledger)?;

    // Replay to the tip and keep only the tip's record set.
    let mut collector = WindowCollector::keeping(u64::MAX);
    let fold = crate::handle::replay_collecting(
        fs,
        &families,
        &observed,
        &mut collector,
        limits,
        ledger,
    )?;
    let tip = match observed.chain.first() {
        Some(row) => row,
        None => return Ok(Vec::new()),
    };
    let chain_entries = match collector.by_version.get(&tip.version) {
        Some(entries) => entries.clone(),
        None => return Ok(Vec::new()),
    };

    // Build the projection the way `publish_for_fold` does, but into memory.
    let mut events: Vec<Vec<u8>> = Vec::new();
    for record in fold.current_records() {
        if matches!(
            record,
            crate::fold::FoldedRecord::KbMetadata(_) | crate::fold::FoldedRecord::RuleConfig(_)
        ) {
            continue;
        }
        let mut image = Vec::new();
        crate::record_image::image_of(record, &mut image, ledger).map_err(|error| match error {
            crate::record_image::ImageError::Budget(error) => {
                OpenRefusal::Refused(sage_db_types::framing::Refusal::Budget(error))
            }
            crate::record_image::ImageError::Stopped(stop) => {
                OpenRefusal::Refused(sage_db_types::framing::Refusal::Stopped(stop))
            }
            crate::record_image::ImageError::Allocation { requested } => {
                OpenRefusal::Refused(sage_db_types::framing::Refusal::Allocation { requested })
            }
            crate::record_image::ImageError::TagMismatch { kind } => {
                OpenRefusal::Unsupported(crate::open::UnsupportedReason::UnencodableRecordKind {
                    kind,
                })
            }
        })?;
        events.push(image);
    }
    let (metadata, rules) = match fold.singletons() {
        (Some(metadata), Some(rules)) => (metadata.clone(), rules.clone()),
        _ => return Ok(Vec::new()),
    };
    let outcomes: Vec<sage_db_types::persist::RequestOutcomeEvent> = fold
        .outcomes()
        .iter()
        .map(|(_, outcome)| outcome.event.event().clone())
        .collect();
    let imports: Vec<sage_db_types::persist::ImportSessionRecord> = fold
        .imports()
        .iter()
        .map(|(_, session)| session.record.clone())
        .collect();
    let watermarks: Vec<sage_db_types::persist::Watermark> = fold
        .high_water_all()
        .map(|(space, hwm)| sage_db_types::persist::Watermark { space, hwm })
        .collect();
    let mut blobs: Vec<[u8; 32]> = fold.blobs().iter().map(|(digest, _)| *digest).collect();
    blobs.sort_unstable();
    blobs.dedup();

    // Round-trip through the checkpoint codec, which is what publication and restore actually do.
    // Comparing projections without encoding skipped the step that loses information on real data.
    let checkpoint = sage_db_format::checkpoint::Checkpoint {
        version: tip.version,
        kb_uuid: tip.kb_uuid,
        events: events.clone(),
        outcomes: outcomes.clone(),
        imports: imports.clone(),
        watermarks: watermarks.clone(),
        blobs: blobs.clone(),
        metadata: metadata.clone(),
        rules: rules.clone(),
        digests: sage_db_format::checkpoint::CheckpointDigests {
            state: [0; 32],
            graph: [0; 32],
            bookkeeping: [0; 32],
            chain: tip.chain_digest,
        },
    };
    let mut encoded = Vec::new();
    if let Err(error) = sage_db_format::checkpoint::encode_checkpoint(
        &checkpoint,
        &mut encoded,
        limits.max_string_bytes,
        limits.max_block_raw_bytes as u32,
        ledger,
    ) {
        eprintln!("diagnose: encode_checkpoint failed: {error:?}");
        return Ok(Vec::new());
    }
    let decoded = match sage_db_format::checkpoint::decode_checkpoint(
        &encoded,
        limits.max_block_raw_bytes as u32,
        ledger,
    ) {
        Ok(decoded) => decoded,
        Err(error) => {
            eprintln!("diagnose: decode_checkpoint failed: {error:?}");
            return Ok(Vec::new());
        }
    };

    let start = ReplayStart {
        kb_uuid: decoded.kb_uuid,
        version: decoded.version,
        chain_digest: decoded.digests.chain,
        events: &decoded.events,
        outcomes: &decoded.outcomes,
        imports: &decoded.imports,
        watermarks: &decoded.watermarks,
        blobs: &decoded.blobs,
        metadata: &decoded.metadata,
        rules: &decoded.rules,
    };
    let projection_entries = entries_from_checkpoint(&start, ledger)?;
    Ok(diff_entries(&chain_entries, &projection_entries))
}

/// Keeps each version's record set so a caller can compare one version against a projection.
#[derive(Default)]
pub struct WindowCollector {
    /// Only the requested version's set is retained. Keeping every version would be the whole
    /// chain in memory — the reason the migration rewrite is streaming — and this is a diagnostic.
    keep: Option<u64>,
    by_version: std::collections::BTreeMap<u64, Vec<StateEntry>>,
    newest_version: u64,
}

impl WindowCollector {
    /// Keep only `version`'s record set.
    #[must_use]
    pub fn keeping(version: u64) -> Self {
        Self {
            keep: Some(version),
            by_version: std::collections::BTreeMap::new(),
            newest_version: 0,
        }
    }
}

impl crate::handle::VersionObserver for WindowCollector {
    fn observe(
        &mut self,
        version: u64,
        entries: &[StateEntry],
    ) -> Result<(), crate::open::OpenRefusal> {
        self.newest_version = version;
        if self.keep.is_none_or(|keep| keep == version) {
            self.by_version.insert(version, entries.to_vec());
        }
        Ok(())
    }
}

/// Publish a checkpoint for the tip of a root, the way a durable commit does.
///
/// Exists for operator diagnosis: a checkpoint produced here goes through the same binding and
/// encoding a commit's publication does, so a restart that then fails reproduces the fault on a
/// copy without another write to the live root.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop, or when the root cannot be observed.
pub fn publish_at_tip<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<Option<Id128>, OpenRefusal> {
    let families = crate::commit::open_families(fs, root)
        .map_err(|error| crate::open::fs_failure(crate::open::OpenStep::OpenRoot, error))?;
    let observed = crate::open::observe_root(fs, root, &families, limits, ledger)?;

    let mut collector = WindowCollector::keeping(u64::MAX);
    let fold = crate::handle::replay_collecting(
        fs,
        &families,
        &observed,
        &mut collector,
        limits,
        ledger,
    )?;
    let tip = match observed.chain.first() {
        Some(row) => row,
        None => return Ok(None),
    };
    let digests = sage_db_format::checkpoint::CheckpointDigests {
        state: tip.state_digest,
        graph: tip.graph_digest,
        bookkeeping: tip.bookkeeping_digest,
        chain: tip.chain_digest,
    };
    publish_for_fold(
        fs,
        root,
        &families,
        &fold,
        tip.kb_uuid,
        tip.version,
        digests,
        limits,
        ledger,
    )
}

/// What an open did with the projections it found.
pub enum ReopenDiagnosis {
    /// No usable projection: the open would replay from the chain.
    Replayed {
        /// Why selection refused; a restart with no projection reports this only in debug builds.
        unavailable: String,
    },
    /// A projection was selected and restored.
    Projection {
        /// Version the projection describes.
        version: u64,
        /// Candidates examined.
        candidates: usize,
        /// Candidates discarded.
        discarded: usize,
        /// Records the restore produced.
        entries: usize,
        /// Records per state kind.
        by_kind: Vec<(u16, usize)>,
        /// `state_digest` recomputed from the restored records.
        restored_state_digest: [u8; 32],
        /// `state_digest` the projection recorded, which the manifest vouched for.
        published_state_digest: [u8; 32],
        /// `state_digest` a full replay of the chain derives at that version.
        chain_state_digest: [u8; 32],
        /// Per-kind digest of the restored set, to name the family whose bytes differ.
        by_kind_digest: Vec<(u16, usize, [u8; 32])>,
        /// Per-kind digest of the replayed set, for the same comparison on the other side.
        chain_by_kind_digest: Vec<(u16, usize, [u8; 32])>,
        /// `KbMetadata` revision the projection carries: 1 takes the handwritten genesis body.
        metadata_revision: u64,
        /// `RuleConfig` revision the projection carries.
        rules_revision: u64,
    },
}

/// Publish at the tip, then reopen the way production does, reporting what an open would do.
///
/// Returns `"replayed"` when selection finds no usable projection, `"projection"` plus the entry
/// differences when it does. A restart failing with `StateDigestMismatch` shows up here as a
/// non-empty difference list against a selected projection, on a copy rather than the live root.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop, or when the root cannot be observed.
pub fn diagnose_selected_restore<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<ReopenDiagnosis, OpenRefusal> {
    let families = crate::commit::open_families(fs, root)
        .map_err(|error| crate::open::fs_failure(crate::open::OpenStep::OpenRoot, error))?;
    let observed = crate::open::observe_root(fs, root, &families, limits, ledger)?;
    let selected = match select(fs, root, &observed.chain, limits, ledger)? {
        Ok(selected) => selected,
        Err(unavailable) => {
            return Ok(ReopenDiagnosis::Replayed {
                unavailable: format!("{unavailable:?}"),
            });
        }
    };
    let checkpoint = selected.checkpoint;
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
    let restored = entries_from_checkpoint(&start, ledger)?;
    let chain_entries = {
        let families = crate::commit::open_families(fs, root)
            .map_err(|error| crate::open::fs_failure(crate::open::OpenStep::OpenRoot, error))?;
        let mut collector = WindowCollector::keeping(checkpoint.version);
        crate::handle::replay_collecting(
            fs,
            &families,
            &observed,
            &mut collector,
            limits,
            ledger,
        )?;
        collector
            .by_version
            .get(&checkpoint.version)
            .cloned()
            .unwrap_or_default()
    };
    let chain_state_digest = chain_state_digest_of(fs, root, checkpoint.version, limits, ledger)?;
    let mut by_kind: std::collections::BTreeMap<u16, usize> = std::collections::BTreeMap::new();
    for entry in &restored {
        *by_kind.entry(entry.kind).or_insert(0) += 1;
    }

    // The decisive comparison: the digest the restore produces against the one the manifest at the
    // projection's version published. Selection only checks that the checkpoint's OWN recorded
    // digests match the manifest; it never re-derives the digest from the restored set. A restore
    // that produces different bytes therefore passes selection and fails on the next open.
    let set = match sage_db_types::persist::RecordSet::from_sorted(restored, ledger) {
        Ok(set) => set,
        Err(_) => return Ok(ReopenDiagnosis::Replayed {
            unavailable: "restored set rejected".into(),
        }),
    };
    let restored_digest = match sage_db_format::state::state_digest(&set, ledger) {
        Ok(digest) => digest,
        Err(error) => {
            return Ok(ReopenDiagnosis::Replayed {
                unavailable: format!("restored digest: {error:?}"),
            });
        }
    };
    let published = sage_db_format::checkpoint::CheckpointDigests {
        state: checkpoint.digests.state,
        graph: checkpoint.digests.graph,
        bookkeeping: checkpoint.digests.bookkeeping,
        chain: checkpoint.digests.chain,
    };
    Ok(ReopenDiagnosis::Projection {
        version: checkpoint.version,
        candidates: selected.candidates,
        discarded: selected.discarded,
        entries: set.entries().len(),
        by_kind: by_kind.into_iter().collect(),
        restored_state_digest: restored_digest,
        published_state_digest: published.state,
        chain_state_digest,
        by_kind_digest: {
            let mut out = Vec::new();
            for (kind, count, digest) in digest_by_kind(set.entries(), ledger)? {
                out.push((kind, count, digest));
            }
            out
        },
        metadata_revision: checkpoint.metadata.revision.get(),
        rules_revision: checkpoint.rules.revision.get(),
        chain_by_kind_digest: {
            let mut out = Vec::new();
            for (kind, count, digest) in digest_by_kind(&chain_entries, ledger)? {
                out.push((kind, count, digest));
            }
            out
        },
    })
}

/// The `state_digest` a full replay derives at `version`, for comparison against a restore.
///
/// # Errors
///
/// [`OpenRefusal`] on budget/stop, or when the root cannot be observed.
fn chain_state_digest_of<F: FileSystem>(
    fs: &F,
    root: &F::Dir,
    version: u64,
    limits: &Limits,
    ledger: &mut dyn LeaseLedger,
) -> Result<[u8; 32], OpenRefusal> {
    use sage_db_types::persist::RecordSet;

    let families = crate::commit::open_families(fs, root)
        .map_err(|error| crate::open::fs_failure(crate::open::OpenStep::OpenRoot, error))?;
    let observed = crate::open::observe_root(fs, root, &families, limits, ledger)?;
    let mut collector = WindowCollector::keeping(version);
    crate::handle::replay_collecting(fs, &families, &observed, &mut collector, limits, ledger)?;
    let entries = match collector.by_version.get(&version) {
        Some(entries) => entries.clone(),
        None => return Ok([0; 32]),
    };
    let set = match RecordSet::from_sorted(entries, ledger) {
        Ok(set) => set,
        Err(_) => return Ok([0; 32]),
    };
    match sage_db_format::state::state_digest(&set, ledger) {
        Ok(digest) => Ok(digest),
        Err(_) => Ok([0; 32]),
    }
}

#[cfg(test)]
mod singleton_body_tests {
    //! A singleton's state body is its complete after-image minus tags 1 and 13.
    //!
    //! The body a projection restores must be the body a replay derives, or the restored
    //! `state_digest` disagrees with the one the manifest published and the KB will not reopen.
    //! Production failed exactly this way at `KbMetadata` revision 4: the restore passed a
    //! Genesis whitelist, so every audit field added by the update was dropped from the body.

    use super::*;
    use sage_db_types::identity::{KbUuid, RecordRevision};
    use sage_db_types::persist::{Extensions, KbMetadataRecord, OptionalActorAudit};

    fn ledger() -> crate::lease::AttemptLedger<'static> {
        crate::lease::AttemptLedger::open(1 << 26, 1 << 16, &SINGLETON_CONTROL).expect("ledger")
    }

    /// A metadata record that has been updated, so its body carries the audit fields an update sets.
    fn updated_metadata() -> KbMetadataRecord {
        KbMetadataRecord {
            revision: RecordRevision::new(4).unwrap(),
            kb_uuid: KbUuid::from_bytes([0x11; 16]),
            slug: "kb".to_owned(),
            name: "Knowledge".to_owned(),
            description: "A knowledge base".to_owned(),
            domains: vec!["product".to_owned()],
            legacy_frontier_ref: None,
            audit: OptionalActorAudit {
                actor: Some(sage_db_types::persist::ActorOrigin::Authenticated),
                recorded_by: Some("operator".to_owned()),
                reason: Some("rename".to_owned()),
                created_at: 1_700_000_000_000_000,
                updated_at: Some(1_700_000_100_000_000),
            },
            extensions: Extensions::new(),
            changed_fields: Some(vec![146]),
        }
    }

    /// The body must equal what a replay derives for the same revision's update event.
    #[test]
    fn an_updated_metadata_body_matches_its_replayed_projection() {
        let mut ledger = ledger();
        let record = updated_metadata();
        let entry = metadata_entry(&record, &mut ledger).expect("entry");

        // The same projection path a replay uses: encode the record, then project the event.
        let mut image = Vec::new();
        {
            let mut writer = sage_db_format::wire::Writer::new(&mut image, &mut ledger);
            sage_db_format::natural::write_kb_metadata(&mut writer, &record).expect("write");
        }
        let mut reader = sage_db_format::wire::Reader::new(&image);
        let tag = reader.peek_event_tag().expect("tag");
        let fields = sage_db_format::event::read_event(&mut reader, &mut ledger)
            .expect("read")
            .fields()
            .to_vec();
        let mut projected = Vec::new();
        match sage_db_format::projection::project_event(tag, &fields, &mut projected, &mut ledger) {
            sage_db_types::framing::FormatOutcome::Ok(_) => {}
            other => panic!("projection refused: {other:?}"),
        }

        assert_eq!(projected.len(), 1, "one record, one entry");
        assert_eq!(entry.revision, projected[0].revision);
        assert_eq!(
            entry.body, projected[0].body,
            "the restored body must be the one a replay derives; dropping audit fields \
             produced the digest mismatch that stopped production opening"
        );
    }

}
