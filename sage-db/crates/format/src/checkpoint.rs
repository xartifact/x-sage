//! Record checkpoint payload (`kind = 3`): the replayed state at one committed version.
//!
//! A checkpoint is an **acceleration projection**, never an authority (`storage.md` §3). It
//! carries what the open path would otherwise derive by replaying every version from Genesis:
//!
//! * the canonical current record set, so `state_digest` can be checked without rebuilding it;
//! * the request outcomes and import sessions that `bookkeeping_digest` covers;
//! * the id-space high-water marks;
//! * the commit version the projection describes plus the four digests the manifest at that
//!   version published. A checkpoint that does not bind is **discarded**, not repaired
//!   (`storage.md` §6): the log remains the only authority.
//!
//! ## Why the whole current set and not a delta
//!
//! `state_digest` (§4.4) hashes the *complete* current set at a version and `graph_digest`
//! hashes the complete live graph. A delta checkpoint would still have to reconstruct that set
//! before proving anything, so it would save bytes but not work — and the work is the cost this
//! file exists to remove.
//!
//! ## What it deliberately does not carry
//!
//! Blob bytes (references still point into `blobs/`), transaction frames, and retained history
//! framing. History reads recompute their framing from transactions on demand (`history.rs`), so
//! a checkpoint never has to stay in step with them.
//!
//! Pure: no filesystem access. Whether a checkpoint can be *found* and whether it still binds to
//! the CURRENT chain is the store's question; whether the bytes are a legal checkpoint is this
//! module's.

use sage_db_types::framing::{CorruptReason, FormatError, UnsupportedReason};
use sage_db_types::identity::KbUuid;
use sage_db_types::ledger::SharedLedger;
use sage_db_types::persist::{ImportSessionRecord, RequestOutcomeEvent, Watermark};

use crate::wire::{ReadError, Reader, WriteError, Writer};

/// Magic of a checkpoint payload.
///
/// Distinct from `SGLB`/`SGLC` so a payload can never be read as a file header by accident.
pub const CHECKPOINT_MAGIC: [u8; 4] = *b"SGCK";

/// The only payload layout this build reads or writes.
///
/// Bumped to 2 when the two singletons moved from event images to records. A layout-1 payload
/// decodes into valid-looking fields but restores the wrong state — the singletons are absent and
/// nothing in the byte stream says so — so it is refused by version rather than migrated. The
/// projections are disposable by definition: a refused one costs a replay, not data.
pub const CHECKPOINT_LAYOUT: u16 = 2;

/// Ceiling on the id-space high-water table (`IdSpace` has nine spaces).
const MAX_ID_SPACES: u32 = 9;

/// Why a checkpoint could not be produced or accepted.
///
/// The ledger and allocator arms stay separate from the byte verdicts because their remedy
/// differs: a retry with a larger allowance can succeed, while damaged bytes cannot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckpointError {
    /// This attempt's ledger refused the work.
    Budget(sage_db_types::ledger::BudgetError),
    /// The caller's control asked to stop.
    Stopped(sage_db_types::query::ControlStop),
    /// The allocator refused a buffer.
    Allocation {
        /// Bytes that were needed.
        requested: usize,
    },
    /// The bytes are not a legal checkpoint.
    Format(FormatError),
}

impl From<sage_db_types::ledger::BudgetError> for CheckpointError {
    fn from(error: sage_db_types::ledger::BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<sage_db_types::query::ControlStop> for CheckpointError {
    fn from(stop: sage_db_types::query::ControlStop) -> Self {
        Self::Stopped(stop)
    }
}

/// The digests a checkpoint binds itself to.
///
/// All four come from the manifest at `version`, which is what lets a reader reject a
/// projection describing a different version, rule set or graph without replaying anything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CheckpointDigests {
    /// `state_digest` of `state`.
    pub state: [u8; 32],
    /// `graph_digest` of the live graph at `version`.
    pub graph: [u8; 32],
    /// `bookkeeping_digest` of the outcomes/imports/watermarks.
    pub bookkeeping: [u8; 32],
    /// `chain_digest` the manifest at `version` published.
    pub chain: [u8; 32],
}

/// Everything one checkpoint publishes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Checkpoint {
    /// The KB this projection describes.
    pub kb_uuid: KbUuid,
    /// Commit version the projection is valid at.
    pub version: u64,
    /// The digests the manifest at `version` published.
    pub digests: CheckpointDigests,
    /// One canonical event image per live record at `version`.
    ///
    /// Stored as the exact event bytes rather than the projected `(kind, key, revision, body)`
    /// tuple because the projection deliberately drops `record_key` (tag 1) and the event tag
    /// itself. Rebuilding a record from it would mean re-synthesising both, and a checkpoint that
    /// can only be read by code that guesses the event tag is not a projection of the log.
    /// One `read_dispatched` call per image reproduces the same `FoldEvent`s replay would.
    pub events: Vec<Vec<u8>>,
    /// Committed request outcomes, ascending by `(principal_id, request_id)`.
    pub outcomes: Vec<RequestOutcomeEvent>,
    /// Committed import sessions, ascending by `import_session_id`.
    pub imports: Vec<ImportSessionRecord>,
    /// Id-space high-water marks, ascending by space.
    pub watermarks: Vec<Watermark>,
    /// The KB metadata singleton as it stands at `version`.
    ///
    /// Carried as a record rather than an event image because the two singletons are the one case
    /// a projection cannot express as events: they are established by a single `Genesis` whose
    /// encoding hard-codes revision 1, and their revisions advance independently — one can be at
    /// revision 3 while the other is still at 1, leaving no event that reproduces the pair.
    pub metadata: sage_db_types::persist::KbMetadataRecord,
    /// The rule-configuration singleton as it stands at `version`.
    pub rules: sage_db_types::persist::RuleConfigRecord,
    /// Every blob the chain's committed events reference, ascending by digest.
    ///
    /// Carried because the open path derives the durability set from the fold's committed blob
    /// union: a projection that restored records without it would leave every referenced blob
    /// looking unreferenced, and a read of any record body would fail as `NotReferenced`.
    pub blobs: Vec<[u8; 32]>,
}

fn corrupt() -> CheckpointError {
    CheckpointError::Format(FormatError::Corrupt(CorruptReason::CheckpointStructure))
}

fn read_error(error: ReadError) -> CheckpointError {
    match error {
        ReadError::Budget(error) => CheckpointError::Budget(error),
        ReadError::Stopped(stop) => CheckpointError::Stopped(stop),
        ReadError::Allocation { requested } => CheckpointError::Allocation { requested },
        // A checkpoint has no per-field ceilings of its own beyond the shared string and
        // block bounds, so every remaining refusal is this payload's shape.
        ReadError::Data(_) | ReadError::Uninterpretable(_) => corrupt(),
    }
}

fn write_error(error: WriteError) -> CheckpointError {
    match error {
        WriteError::Budget(error) => CheckpointError::Budget(error),
        WriteError::Stopped(stop) => CheckpointError::Stopped(stop),
        WriteError::Allocation { requested } => CheckpointError::Allocation { requested },
        WriteError::Data(_) | WriteError::MissingRequiredField { .. } | WriteError::Internal { .. } => {
            corrupt()
        }
    }
}
/// Encode a complete checkpoint payload into `out`, which must be empty.
///
/// # Errors
///
/// [`CheckpointError`]; on any error `out` is left empty.
pub fn encode_checkpoint(
    checkpoint: &Checkpoint,
    out: &mut Vec<u8>,
    max_string_bytes: u32,
    max_entry_bytes: u32,
    ledger: &mut dyn SharedLedger,
) -> Result<(), CheckpointError> {
    ledger.checkpoint()?;
    if !out.is_empty() || checkpoint.version == 0 {
        // Version 0 is the genesis placeholder and never a committed observation.
        return Err(corrupt());
    }

    // Pass 1 measures, so admission is one exact charge and a refusal leaves nothing behind.
    let mut total = CHECKPOINT_MAGIC.len() + 2 + 16 + 8 + 4 * 32;
    total = total.checked_add(4).ok_or_else(corrupt)?;
    for event in &checkpoint.events {
        ledger.checkpoint()?;
        if event.len() > max_entry_bytes as usize {
            return Err(corrupt());
        }
        total = total
            .checked_add(4 + event.len())
            .ok_or_else(corrupt)?;
    }
    total = total.checked_add(4).ok_or_else(corrupt)?;
    for outcome in &checkpoint.outcomes {
        ledger.checkpoint()?;
        if outcome.principal_id.len() > max_string_bytes as usize
            || outcome.request_id.len() > max_string_bytes as usize
        {
            return Err(corrupt());
        }
        total = total
            .checked_add(
                4 + outcome.principal_id.len()
                    + 4
                    + outcome.request_id.len()
                    + 32
                    + 32
                    + 8,
            )
            .ok_or_else(corrupt)?;
    }
    total = total.checked_add(4).ok_or_else(corrupt)?;
    for import in &checkpoint.imports {
        ledger.checkpoint()?;
        if import.import_session_id.len() > max_string_bytes as usize {
            return Err(corrupt());
        }
        total = total
            .checked_add(
                4 + import.import_session_id.len()
                    + 2
                    + 32
                    + 32
                    + 4
                    + import.expected_counts.len() * 10
                    + 1,
            )
            .ok_or_else(corrupt)?;
    }
    total = total.checked_add(4).ok_or_else(corrupt)?;
    for _ in &checkpoint.blobs {
        ledger.checkpoint()?;
        total = total.checked_add(32).ok_or_else(corrupt)?;
    }
    total = total.checked_add(4).ok_or_else(corrupt)?;
    for _ in &checkpoint.watermarks {
        ledger.checkpoint()?;
        total = total.checked_add(2 + 16).ok_or_else(corrupt)?;
    }

    // The two singletons are measured by encoding them into a scratch buffer with the same
    // writer rather than by a second size formula. A formula would have to mirror every optional
    // field and every string length, and a mismatch only shows up as a debug assertion after the
    // real encode has already charged for different bytes.
    let mut scratch: Vec<u8> = Vec::new();
    {
        let mut probe = Writer::new(&mut scratch, ledger);
        write_metadata(&mut probe, &checkpoint.metadata)?;
        write_rules(&mut probe, &checkpoint.rules)?;
    }
    total = total
        .checked_add(scratch.len())
        .ok_or_else(corrupt)?;

    ledger.try_charge(total as u64)?;
    out.try_reserve_exact(total)
        .map_err(|_| CheckpointError::Allocation { requested: total })?;

    let mut writer = Writer::new(out, ledger);
    write_all(&mut writer, checkpoint)?;
    Ok(())
}

fn write_all(writer: &mut Writer<'_>, checkpoint: &Checkpoint) -> Result<(), CheckpointError> {
    writer.bytes(&CHECKPOINT_MAGIC).map_err(write_error)?;
    writer.u16(CHECKPOINT_LAYOUT).map_err(write_error)?;
    writer
        .bytes(checkpoint.kb_uuid.as_bytes())
        .map_err(write_error)?;
    writer.u64(checkpoint.version).map_err(write_error)?;
    writer.bytes(&checkpoint.digests.state).map_err(write_error)?;
    writer.bytes(&checkpoint.digests.graph).map_err(write_error)?;
    writer
        .bytes(&checkpoint.digests.bookkeeping)
        .map_err(write_error)?;
    writer.bytes(&checkpoint.digests.chain).map_err(write_error)?;

    writer.count(checkpoint.events.len()).map_err(write_error)?;
    for event in &checkpoint.events {
        writer.blob(event).map_err(write_error)?;
    }

    writer.count(checkpoint.outcomes.len()).map_err(write_error)?;
    for outcome in &checkpoint.outcomes {
        // The canonical event codec, not a hand-listed field subset: `recorded_by` is a
        // required field, and audit/`extensions` are canonical state the format forbids
        // dropping. Re-using the one reader/writer pair is also what keeps a checkpoint from
        // becoming a second, subtly different encoding of the same record.
        crate::natural::write_request_outcome(writer, outcome).map_err(write_error)?;
    }

    writer.count(checkpoint.imports.len()).map_err(write_error)?;
    for import in &checkpoint.imports {
        // Same reasoning as the outcome codec: `audit`/`extensions` are canonical state, and
        // re-using the registered reader/writer pair keeps one encoding of an import row.
        crate::natural::write_import_bookkeeping(writer, import).map_err(write_error)?;
    }

    writer.count(checkpoint.blobs.len()).map_err(write_error)?;
    for digest in &checkpoint.blobs {
        writer.bytes(digest).map_err(write_error)?;
    }

    // The two singletons, as records rather than events: their revisions advance independently,
    // so no registered event reproduces the pair once one has moved past revision 1.
    write_metadata(writer, &checkpoint.metadata)?;
    write_rules(writer, &checkpoint.rules)?;

    writer
        .count(checkpoint.watermarks.len())
        .map_err(write_error)?;
    for watermark in &checkpoint.watermarks {
        writer.u16(watermark.space.as_u16()).map_err(write_error)?;
        writer.u128(watermark.hwm).map_err(write_error)?;
    }
    Ok(())
}

/// Decode a checkpoint payload.
///
/// # Errors
///
/// [`CheckpointError`]. Every failure leaves the caller without a projection rather than with a
/// partially trusted one: a checkpoint is either wholly usable or discarded.
pub fn decode_checkpoint(
    bytes: &[u8],
    max_entry_bytes: u32,
    ledger: &mut dyn SharedLedger,
) -> Result<Checkpoint, CheckpointError> {
    ledger.try_charge(bytes.len() as u64)?;
    ledger.checkpoint()?;

    let mut reader = Reader::new(bytes);
    if reader.take_exact(4).map_err(read_error)? != CHECKPOINT_MAGIC {
        return Err(CheckpointError::Format(FormatError::UnsupportedFormat(
            UnsupportedReason::Magic,
        )));
    }
    if reader.u16().map_err(read_error)? != CHECKPOINT_LAYOUT {
        return Err(CheckpointError::Format(FormatError::UnsupportedFormat(
            UnsupportedReason::BlockKind(CHECKPOINT_LAYOUT),
        )));
    }
    let kb_uuid = KbUuid::from_bytes(
        reader
            .take_exact(16)
            .map_err(read_error)?
            .try_into()
            .map_err(|_| corrupt())?,
    );
    let version = reader.u64().map_err(read_error)?;
    if version == 0 {
        return Err(corrupt());
    }
    let digests = CheckpointDigests {
        state: reader.digest32().map_err(read_error)?.into(),
        graph: reader.digest32().map_err(read_error)?.into(),
        bookkeeping: reader.digest32().map_err(read_error)?.into(),
        chain: reader.digest32().map_err(read_error)?.into(),
    };

    let entry_count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut events = Vec::new();
    events
        .try_reserve_exact(entry_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: entry_count.saturating_mul(64),
        })?;
    for _ in 0..entry_count {
        ledger.checkpoint()?;
        // Each image is kept verbatim: it is the exact event replay would read from a
        // transaction, so the open path can dispatch it without re-synthesising a header.
        events.push(
            reader
                .blob(max_entry_bytes)
                .map_err(read_error)?
                .to_vec(),
        );
    }

    let outcome_count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut outcomes = Vec::new();
    outcomes
        .try_reserve_exact(outcome_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: outcome_count.saturating_mul(80),
        })?;
    for _ in 0..outcome_count {
        ledger.checkpoint()?;
        // The canonical event reader, mirroring the writer. Anything it refuses is a payload
        // shape this file could not have produced, so it stays this file's own verdict.
        let outcome = crate::natural::read_request_outcome(&mut reader, ledger).map_err(read_error)?;
        outcomes.push(outcome);
    }

    let import_count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut imports = Vec::new();
    imports
        .try_reserve_exact(import_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: import_count,
        })?;
    for _ in 0..import_count {
        ledger.checkpoint()?;
        let import = crate::natural::read_import_bookkeeping(&mut reader, ledger).map_err(read_error)?;
        imports.push(import);
    }

    let blob_count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut blobs = Vec::new();
    blobs
        .try_reserve_exact(blob_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: blob_count.saturating_mul(32),
        })?;
    let mut previous_blob: Option<[u8; 32]> = None;
    for _ in 0..blob_count {
        ledger.checkpoint()?;
        let digest = reader.digest32().map_err(read_error)?;
        // Ascending and unique, so the projection has exactly one encoding per set.
        if previous_blob.is_some_and(|prev| prev >= digest) {
            return Err(corrupt());
        }
        previous_blob = Some(digest);
        blobs.push(digest);
    }

    // Same order the writer emits: blobs, then the two singletons, then the watermarks. A
    // mismatched order still decodes — every field is length-prefixed — so it surfaces as a
    // structure refusal far from the cause rather than as an obvious parse error.
    let metadata = read_metadata(&mut reader, max_entry_bytes)?;
    let rules = read_rules(&mut reader, max_entry_bytes)?;

    let watermark_count = reader.count(MAX_ID_SPACES).map_err(read_error)? as usize;
    let mut watermarks = Vec::new();
    watermarks
        .try_reserve_exact(watermark_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: watermark_count.saturating_mul(18),
        })?;
    for _ in 0..watermark_count {
        let space = sage_db_types::persist::IdSpace::from_u16(reader.u16().map_err(read_error)?)
            .ok_or_else(corrupt)?;
        watermarks.push(Watermark {
            space,
            hwm: reader.u128().map_err(read_error)?,
        });
    }

    // No trailing bytes: the declared counts are the whole payload, so slack means a wrong length.
    if !reader.is_empty() {
        return Err(corrupt());
    }

    Ok(Checkpoint {
        kb_uuid,
        version,
        digests,
        events,
        outcomes,
        imports,
        watermarks,
        blobs,
        metadata,
        rules,
    })
}

/// Write one `KbMetadataRecord` as a self-describing field sequence.
///
/// Not an event image: the singleton's revision may be anything from 1 upward, and no registered
/// event carries an arbitrary singleton revision. The layout mirrors the record's fields in
/// ascending tag order so a reader can be written against the same table.
fn write_metadata(
    writer: &mut Writer<'_>,
    record: &sage_db_types::persist::KbMetadataRecord,
) -> Result<(), CheckpointError> {
    let revision = record.revision.get();
    let layer_bytes: [u8; 0] = [];
    let _ = layer_bytes;
    writer.u64(revision).map_err(write_error)?;
    writer.bytes(record.kb_uuid.as_bytes()).map_err(write_error)?;
    writer.str(&record.slug).map_err(write_error)?;
    writer.str(&record.name).map_err(write_error)?;
    writer.str(&record.description).map_err(write_error)?;
    writer.count(record.domains.len()).map_err(write_error)?;
    for domain in &record.domains {
        writer.str(domain).map_err(write_error)?;
    }
    match record.legacy_frontier_ref {
        Some(digest) => {
            writer.u8(1).map_err(write_error)?;
            writer.bytes(&digest).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    write_optional_audit(writer, &record.audit)?;
    write_extensions(writer, &record.extensions)?;
    match &record.changed_fields {
        Some(tags) => {
            writer.u8(1).map_err(write_error)?;
            writer.count(tags.len()).map_err(write_error)?;
            for tag in tags {
                writer.u16(*tag).map_err(write_error)?;
            }
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    Ok(())
}

fn read_metadata(reader: &mut Reader<'_>, max_string: u32) -> Result<sage_db_types::persist::KbMetadataRecord, CheckpointError> {
    let revision = sage_db_types::identity::RecordRevision::new(reader.u64().map_err(read_error)?)
        .ok_or_else(corrupt)?;
    let kb_uuid = KbUuid::from_bytes(
        reader
            .take_exact(16)
            .map_err(read_error)?
            .try_into()
            .map_err(|_| corrupt())?,
    );
    let slug = reader.str(max_string).map_err(read_error)?.to_string();
    let name = reader.str(max_string).map_err(read_error)?.to_string();
    let description = reader.str(max_string).map_err(read_error)?.to_string();
    let domain_count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut domains = Vec::new();
    domains
        .try_reserve_exact(domain_count)
        .map_err(|_| CheckpointError::Allocation {
            requested: domain_count.saturating_mul(8),
        })?;
    for _ in 0..domain_count {
        domains.push(reader.str(max_string).map_err(read_error)?.to_string());
    }
    let legacy_frontier_ref = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(reader.digest32().map_err(read_error)?),
        _ => return Err(corrupt()),
    };
    let audit = read_optional_audit(reader, max_string)?;
    let extensions = read_extensions(reader, max_string)?;
    let changed_fields = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => {
            let count = reader.count(u32::MAX).map_err(read_error)? as usize;
            let mut tags = Vec::new();
            tags.try_reserve_exact(count)
                .map_err(|_| CheckpointError::Allocation { requested: count * 2 })?;
            for _ in 0..count {
                tags.push(reader.u16().map_err(read_error)?);
            }
            Some(tags)
        }
        _ => return Err(corrupt()),
    };
    Ok(sage_db_types::persist::KbMetadataRecord {
        revision,
        kb_uuid,
        slug,
        name,
        description,
        domains,
        legacy_frontier_ref,
        audit,
        extensions,
        changed_fields,
    })
}

fn write_rules(
    writer: &mut Writer<'_>,
    record: &sage_db_types::persist::RuleConfigRecord,
) -> Result<(), CheckpointError> {
    writer.u64(record.revision.get()).map_err(write_error)?;
    writer.u16(record.profile.as_u16()).map_err(write_error)?;
    match record.from_profile {
        Some(profile) => {
            writer.u8(1).map_err(write_error)?;
            writer.u16(profile.as_u16()).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    writer.bytes(&record.rules_digest).map_err(write_error)?;
    writer.bytes(&record.rules_ref).map_err(write_error)?;
    match record.dry_run_report_ref {
        Some(digest) => {
            writer.u8(1).map_err(write_error)?;
            writer.bytes(&digest).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    write_optional_audit(writer, &record.audit)?;
    write_extensions(writer, &record.extensions)?;
    Ok(())
}

fn read_rules(reader: &mut Reader<'_>, max_string: u32) -> Result<sage_db_types::persist::RuleConfigRecord, CheckpointError> {
    let revision = sage_db_types::identity::RecordRevision::new(reader.u64().map_err(read_error)?)
        .ok_or_else(corrupt)?;
    let profile = sage_db_types::relation::RuleProfile::from_u16(reader.u16().map_err(read_error)?)
        .ok_or_else(corrupt)?;
    let from_profile = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(
            sage_db_types::relation::RuleProfile::from_u16(reader.u16().map_err(read_error)?)
                .ok_or_else(corrupt)?,
        ),
        _ => return Err(corrupt()),
    };
    let rules_digest = reader.digest32().map_err(read_error)?;
    let rules_ref = reader.digest32().map_err(read_error)?;
    let dry_run_report_ref = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(reader.digest32().map_err(read_error)?),
        _ => return Err(corrupt()),
    };
    let audit = read_optional_audit(reader, max_string)?;
    let extensions = read_extensions(reader, max_string)?;
    Ok(sage_db_types::persist::RuleConfigRecord {
        revision,
        profile,
        from_profile,
        rules_digest,
        rules_ref,
        dry_run_report_ref,
        audit,
        extensions,
        changed_fields: None,
    })
}

fn write_optional_audit(
    writer: &mut Writer<'_>,
    audit: &sage_db_types::persist::OptionalActorAudit,
) -> Result<(), CheckpointError> {
    match audit.actor {
        Some(actor) => {
            writer.u8(1).map_err(write_error)?;
            writer.u16(actor.as_u16()).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    match &audit.recorded_by {
        Some(value) => {
            writer.u8(1).map_err(write_error)?;
            writer.str(value).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    match &audit.reason {
        Some(value) => {
            writer.u8(1).map_err(write_error)?;
            writer.str(value).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    writer.i64(audit.created_at).map_err(write_error)?;
    match audit.updated_at {
        Some(value) => {
            writer.u8(1).map_err(write_error)?;
            writer.i64(value).map_err(write_error)?;
        }
        None => writer.u8(0).map_err(write_error)?,
    }
    Ok(())
}

fn read_optional_audit(
    reader: &mut Reader<'_>,
    max_string: u32,
) -> Result<sage_db_types::persist::OptionalActorAudit, CheckpointError> {
    let actor = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(
            sage_db_types::persist::ActorOrigin::from_u16(reader.u16().map_err(read_error)?)
                .ok_or_else(corrupt)?,
        ),
        _ => return Err(corrupt()),
    };
    let recorded_by = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(reader.str(max_string).map_err(read_error)?.to_string()),
        _ => return Err(corrupt()),
    };
    let reason = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(reader.str(max_string).map_err(read_error)?.to_string()),
        _ => return Err(corrupt()),
    };
    let created_at = reader.i64().map_err(read_error)?;
    let updated_at = match reader.u8().map_err(read_error)? {
        0 => None,
        1 => Some(reader.i64().map_err(read_error)?),
        _ => return Err(corrupt()),
    };
    Ok(sage_db_types::persist::OptionalActorAudit {
        actor,
        recorded_by,
        reason,
        created_at,
        updated_at,
    })
}

fn write_extensions(
    writer: &mut Writer<'_>,
    extensions: &sage_db_types::persist::Extensions,
) -> Result<(), CheckpointError> {
    writer.count(extensions.entries().len()).map_err(write_error)?;
    for (key, value) in extensions.entries() {
        writer.str(key).map_err(write_error)?;
        writer.blob(value).map_err(write_error)?;
    }
    Ok(())
}

fn read_extensions(
    reader: &mut Reader<'_>,
    max_string: u32,
) -> Result<sage_db_types::persist::Extensions, CheckpointError> {
    let count = reader.count(u32::MAX).map_err(read_error)? as usize;
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| CheckpointError::Allocation {
            requested: count.saturating_mul(32),
        })?;
    for _ in 0..count {
        let key = reader.str(max_string).map_err(read_error)?.to_string();
        let value = reader.blob(max_string).map_err(read_error)?.to_vec();
        entries.push((key, value));
    }
    let mut extensions = sage_db_types::persist::Extensions::new();
    for (key, value) in entries {
        extensions.insert(&key, value).map_err(|_| corrupt())?;
    }
    Ok(extensions)
}

/// Whether a checkpoint still describes the version and digests the reader observed.
///
/// This is the discard rule from `storage.md` §6: a mismatch drops the projection rather than
/// repairing it, because the log is the authority and a "fixed" projection would be a second one.
#[must_use]
pub fn checkpoint_binds(
    checkpoint: &Checkpoint,
    version: u64,
    digests: &CheckpointDigests,
) -> bool {
    checkpoint.version == version && checkpoint.digests == *digests
}

#[cfg(test)]
mod tests {
    use super::*;
    use sage_db_types::ledger::BudgetError;
    use sage_db_types::query::{ControlStop, QueryControl, RunToCompletion};

    /// A ledger with no ceiling: these tests are about bytes, not budgets.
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

    fn sample() -> Checkpoint {
        Checkpoint {
            kb_uuid: KbUuid::from_bytes([7; 16]),
            version: 9,
            digests: CheckpointDigests {
                state: [1; 32],
                graph: [2; 32],
                bookkeeping: [3; 32],
                chain: [4; 32],
            },
            events: vec![vec![1, 2, 3], vec![9]],
            outcomes: vec![],
            imports: vec![],
            watermarks: vec![],
            blobs: vec![[0x11; 32], [0x22; 32]],
            metadata: sage_db_types::persist::KbMetadataRecord {
                revision: sage_db_types::identity::RecordRevision::FIRST,
                kb_uuid: KbUuid::from_bytes([7; 16]),
                slug: "kb".to_owned(),
                name: "KB".to_owned(),
                description: "d".to_owned(),
                domains: vec!["engineering".to_owned()],
                legacy_frontier_ref: None,
                audit: sage_db_types::persist::OptionalActorAudit {
                    actor: None,
                    recorded_by: None,
                    reason: None,
                    created_at: 1,
                    updated_at: None,
                },
                extensions: sage_db_types::persist::Extensions::new(),
                changed_fields: None,
            },
            rules: sage_db_types::persist::RuleConfigRecord {
                revision: sage_db_types::identity::RecordRevision::FIRST,
                profile: sage_db_types::relation::RuleProfile::FormalV1,
                from_profile: None,
                rules_digest: [5; 32],
                rules_ref: [6; 32],
                dry_run_report_ref: None,
                audit: sage_db_types::persist::OptionalActorAudit {
                    actor: None,
                    recorded_by: None,
                    reason: None,
                    created_at: 1,
                    updated_at: None,
                },
                extensions: sage_db_types::persist::Extensions::new(),
                changed_fields: None,
            },
        }
    }

    fn encode(checkpoint: &Checkpoint) -> Vec<u8> {
        let mut out = Vec::new();
        encode_checkpoint(checkpoint, &mut out, 1024, 1 << 20, &mut Open).unwrap();
        out
    }

    #[test]
    fn round_trips_exactly() {
        let checkpoint = sample();
        let decoded = decode_checkpoint(&encode(&checkpoint), 1 << 20, &mut Open).unwrap();
        assert_eq!(decoded, checkpoint);
    }

    #[test]
    fn event_images_are_preserved_verbatim() {
        // Not merely "decodes": each image must be byte-identical, because replay dispatches it.
        let checkpoint = sample();
        let decoded = decode_checkpoint(&encode(&checkpoint), 1 << 20, &mut Open).unwrap();
        assert_eq!(decoded.events, checkpoint.events);
    }

    #[test]
    fn metadata_round_trips_alone() {
        let checkpoint = sample();
        let mut out = Vec::new();
        write_metadata(&mut Writer::new(&mut out, &mut Open), &checkpoint.metadata).unwrap();
        let mut reader = Reader::new(&out);
        let back = read_metadata(&mut reader, 1024).unwrap();
        assert_eq!(back, checkpoint.metadata);
        assert!(reader.is_empty(), "the reader consumed every byte");
    }

    #[test]
    fn rules_round_trip_alone() {
        let checkpoint = sample();
        let mut out = Vec::new();
        write_rules(&mut Writer::new(&mut out, &mut Open), &checkpoint.rules).unwrap();
        let mut reader = Reader::new(&out);
        let back = read_rules(&mut reader, 1024).unwrap();
        assert_eq!(back, checkpoint.rules);
        assert!(reader.is_empty());
    }

    #[test]
    fn refuses_a_foreign_magic() {
        let mut bytes = encode(&sample());
        bytes[0] = b'X';
        assert!(matches!(
            decode_checkpoint(&bytes, 1 << 20, &mut Open),
            Err(CheckpointError::Format(FormatError::UnsupportedFormat(_)))
        ));
    }

    #[test]
    fn refuses_trailing_bytes() {
        let mut bytes = encode(&sample());
        bytes.push(0);
        assert!(decode_checkpoint(&bytes, 1 << 20, &mut Open).is_err());
    }

    #[test]
    fn refuses_a_zero_version() {
        let mut checkpoint = sample();
        checkpoint.version = 0;
        let mut out = Vec::new();
        assert!(encode_checkpoint(&checkpoint, &mut out, 1024, 1 << 20, &mut Open).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn refuses_a_nonempty_buffer() {
        let mut out = vec![0u8];
        assert!(encode_checkpoint(&sample(), &mut out, 1024, 1 << 20, &mut Open).is_err());
    }

    #[test]
    fn binding_requires_the_version_and_all_four_digests() {
        let checkpoint = sample();
        assert!(checkpoint_binds(&checkpoint, 9, &checkpoint.digests));
        assert!(!checkpoint_binds(&checkpoint, 8, &checkpoint.digests));
        for swap in 0..4 {
            let mut other = checkpoint.digests;
            match swap {
                0 => other.state = [0; 32],
                1 => other.graph = [0; 32],
                2 => other.bookkeeping = [0; 32],
                _ => other.chain = [0; 32],
            }
            assert!(!checkpoint_binds(&checkpoint, 9, &other));
        }
    }

    #[test]
    fn a_truncated_payload_is_refused() {
        let bytes = encode(&sample());
        assert!(decode_checkpoint(&bytes[..bytes.len() - 1], 1 << 20, &mut Open).is_err());
    }

    #[test]
    fn an_empty_payload_is_refused() {
        assert!(decode_checkpoint(&[], 1 << 20, &mut Open).is_err());
    }
}
