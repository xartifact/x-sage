//! Canonical event images for folded records.
//!
//! A checkpoint stores each live record as the event bytes replay would read, so restoring it can
//! use the same dispatcher every other path uses instead of a second, checkpoint-only decoder. The
//! projection that produces `StateEntry` drops `record_key` and the event tag, so those images
//! cannot be reconstructed from a `StateEntry` — they must come from the record, which is what
//! this module does.
//!
//! ## Choosing the event tag
//!
//! A record carries its revision and lifecycle state, and the tag follows from those two facts
//! rather than from a stored "which event was this" field: revision 1 with a live status is a
//! creation, a later revision is a revision, and a terminal status selects the retirement tag.
//! Each writer validates that choice against the record it is given, so a wrong inference is a
//! refused encode rather than a silently different image.

use sage_db_format::wire::Writer;
use crate::fold::FoldedRecord;
use sage_db_types::identity::RecordRevision;
use sage_db_types::persist::{ClaimStatus, ModelStatus, ProposalStatus};

/// Why an image could not be produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageError {
    /// The ledger refused the work.
    Budget(sage_db_types::ledger::BudgetError),
    /// The caller asked to stop.
    Stopped(sage_db_types::query::ControlStop),
    /// The allocator refused a buffer.
    Allocation {
        /// Bytes that were needed.
        requested: usize,
    },
    /// The writer rejected the record for its chosen tag.
    ///
    /// A programming error in this module, not a data verdict: the record came from a fold that
    /// already accepted it, so a writer refusal means the tag inference is wrong.
    TagMismatch,
}

impl From<sage_db_types::ledger::BudgetError> for ImageError {
    fn from(error: sage_db_types::ledger::BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<sage_db_types::query::ControlStop> for ImageError {
    fn from(stop: sage_db_types::query::ControlStop) -> Self {
        Self::Stopped(stop)
    }
}

fn map_write(error: sage_db_format::wire::WriteError) -> ImageError {
    match error {
        sage_db_format::wire::WriteError::Budget(error) => ImageError::Budget(error),
        sage_db_format::wire::WriteError::Stopped(stop) => ImageError::Stopped(stop),
        sage_db_format::wire::WriteError::Allocation { requested } => {
            ImageError::Allocation { requested }
        }
        // A refused encode of a record the fold accepted means the tag chosen here is wrong.
        _ => ImageError::TagMismatch,
    }
}

/// The canonical event image of one folded record.
///
/// `out` receives the bytes. Writers that take no event argument choose their own tag from the
/// record's revision, which removes a whole class of "did this module pick the right tag" mistakes
/// for the records that have one obvious shape.
///
/// # Errors
///
/// [`ImageError`]. A writer refusal is `TagMismatch`: the record came from a fold that already
/// accepted it, so the only way an encode can fail here is this module choosing the wrong event.
pub fn image_of(
    record: &FoldedRecord,
    out: &mut Vec<u8>,
    ledger: &mut dyn sage_db_types::ledger::SharedLedger,
) -> Result<(), ImageError> {
    use sage_db_format::assertion::{AssertionEvent, write_assertion};
    use sage_db_format::claim::{ClaimEvent, write_claim};
    use sage_db_format::collection::{
        write_checkpoint, write_frontier, write_proposal, write_vector,
    };
    use sage_db_format::evidence::{EvidenceEvent, LinkEvent, write_evidence, write_link};
    use sage_db_format::natural::{
        ModelEvent, write_asset, write_kb_metadata, write_model, write_rule_profile_changed,
    };
    use sage_db_format::term::{TermEvent, write_term};

    let mut writer = Writer::new(out, ledger);
    match record {
        FoldedRecord::Term(term) => {
            // `retired` is a status, not a later revision, and it selects its own tag.
            let event = if term.retired {
                TermEvent::Retired
            } else if term.revision == RecordRevision::FIRST {
                TermEvent::Created
            } else {
                TermEvent::Revised
            };
            write_term(&mut writer, event, term).map_err(map_write)
        }
        FoldedRecord::Assertion(assertion) => {
            let event = if assertion.retracted {
                AssertionEvent::Retracted
            } else if assertion.revision == RecordRevision::FIRST {
                AssertionEvent::Created
            } else {
                AssertionEvent::Revised
            };
            write_assertion(&mut writer, event, assertion).map_err(map_write)
        }
        FoldedRecord::Claim(claim) => {
            // The lifecycle status decides, because superseded/rejected are terminal whatever the
            // revision says.
            let event = match (claim.revision == RecordRevision::FIRST, claim.status) {
                (_, ClaimStatus::Superseded) => ClaimEvent::Superseded,
                (_, ClaimStatus::Rejected) => ClaimEvent::Rejected,
                (true, ClaimStatus::Accepted) => ClaimEvent::Created,
                (false, ClaimStatus::Accepted) => ClaimEvent::Revised,
            };
            write_claim(&mut writer, event, claim).map_err(map_write)
        }
        FoldedRecord::Evidence(evidence) => {
            let event = if evidence.revision == RecordRevision::FIRST {
                EvidenceEvent::Created
            } else {
                EvidenceEvent::Revised
            };
            write_evidence(&mut writer, event, evidence).map_err(map_write)
        }
        FoldedRecord::EvidenceLink(link) => {
            // A link has only creation and retraction; revision 1 means it was never retracted.
            let event = if link.revision == RecordRevision::FIRST {
                LinkEvent::Created
            } else {
                LinkEvent::Retracted
            };
            write_link(&mut writer, event, link).map_err(map_write)
        }
        FoldedRecord::Vector(vector) => {
            // Vectors carry no revision chain; the retired flag is the only transition.
            let retired = matches!(vector.status, sage_db_types::persist::VectorStatus::Retired);
            write_vector(&mut writer, retired, vector).map_err(map_write)
        }
        FoldedRecord::Proposal(proposal) => {
            // "Decided" is the writer's only branch, and it is exactly a non-pending status.
            let decided = !matches!(proposal.status, ProposalStatus::Pending);
            write_proposal(&mut writer, decided, proposal).map_err(map_write)
        }
        FoldedRecord::FrontierEntry(frontier) => {
            write_frontier(&mut writer, frontier).map_err(map_write)
        }
        FoldedRecord::SessionCheckpoint(session) => {
            write_checkpoint(&mut writer, session).map_err(map_write)
        }
        FoldedRecord::Asset(asset) => write_asset(&mut writer, asset).map_err(map_write),
        FoldedRecord::Model(model) => {
            let event = match (model.revision == RecordRevision::FIRST, model.status) {
                (_, ModelStatus::Retired) => ModelEvent::Retired,
                (true, _) => ModelEvent::Registered,
                (false, _) => ModelEvent::Updated,
            };
            write_model(&mut writer, event, model).map_err(map_write)
        }
        // Revision 1 of either singleton belongs to the Genesis event, which establishes both at
        // once; there is no standalone "create" event for them, and the writers refuse one. A
        // projection therefore cannot encode them record by record — see `genesis_image`, which
        // emits the pair as the single event they came from.
        FoldedRecord::KbMetadata(metadata) if metadata.revision != RecordRevision::FIRST => {
            write_kb_metadata(&mut writer, metadata).map_err(map_write)
        }
        FoldedRecord::RuleConfig(rules) if rules.revision != RecordRevision::FIRST => {
            write_rule_profile_changed(&mut writer, rules).map_err(map_write)
        }
        FoldedRecord::KbMetadata(_) | FoldedRecord::RuleConfig(_) => Err(ImageError::TagMismatch),
    }
}

/// Whether this record is one half of the Genesis pair.
///
/// The two singletons are established by a single `Genesis` event at revision 1, so a projection
/// that emitted them individually would produce two events where the log had one — and neither
/// has a standalone creation tag for a writer to emit.
#[must_use]
pub fn is_genesis_half(record: &FoldedRecord) -> bool {
    match record {
        FoldedRecord::KbMetadata(metadata) => metadata.revision == RecordRevision::FIRST,
        FoldedRecord::RuleConfig(rules) => rules.revision == RecordRevision::FIRST,
        _ => false,
    }
}

/// The canonical `Genesis` event image for the singletons a projection holds at revision 1.
///
/// Both halves are required: `write_genesis` refuses a record missing either, because the event is
/// defined as establishing both. The caller passes the pair it took out of the record set.
///
/// # Errors
///
/// [`ImageError::TagMismatch`] when a half is absent or not at revision 1.
pub fn genesis_image(
    metadata: &sage_db_types::persist::KbMetadataRecord,
    rules: &sage_db_types::persist::RuleConfigRecord,
    out: &mut Vec<u8>,
    ledger: &mut dyn sage_db_types::ledger::SharedLedger,
) -> Result<(), ImageError> {
    use sage_db_format::structural::write_genesis;
    use sage_db_types::persist::{GenesisMetadata, GenesisRecord, GenesisRules};

    let record = GenesisRecord {
        // Genesis's own creation time is the metadata's: the event establishes it, so the two
        // cannot disagree and no separate field exists to disagree with.
        created_at: metadata.audit.created_at,
        reason: rules.audit.reason.clone(),
        metadata: GenesisMetadata {
            kb_uuid: metadata.kb_uuid,
            slug: metadata.slug.clone(),
            name: metadata.name.clone(),
            description: metadata.description.clone(),
            domains: metadata.domains.clone(),
            extensions: metadata.extensions.clone(),
        },
        rules: GenesisRules {
            profile: rules.profile,
            rules_digest: rules.rules_digest,
            rules_ref: rules.rules_ref,
            extensions: rules.extensions.clone(),
        },
    };
    let mut writer = Writer::new(out, ledger);
    write_genesis(&mut writer, &record).map_err(map_write)
}
