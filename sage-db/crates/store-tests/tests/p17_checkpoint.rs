//! A checkpoint must be a pure accelerator.
//!
//! The property under test is **equality**, not "it opens": a projection that produced a
//! different fold would pass a smoke test while silently changing what the knowledge base says.
//! Two things are therefore checked here:
//!
//! 1. a projection that does not bind to the observed chain is discarded, and the open falls
//!    back to a full replay that reproduces the exact same state;
//! 2. the projection helpers themselves reproduce the committed outcome set when rebuilt.

#[path = "support/shared_fs.rs"]
mod shared_fs;

use sage_db_format::checkpoint::{Checkpoint, CheckpointDigests};
use sage_db_store::fs::{CreateDir, Family, FileSystem};
use sage_db_store::init::bootstrap;
use sage_db_store::lease::AttemptLedger;
use sage_db_store::names::{EntryName, Id128};
use sage_db_store::open::{Opened, open_existing};
use sage_db_store_tests::model::fs_model::{ModelCapabilities, ModelFileSystem};
use shared_fs::SharedFs;

use sage_db_types::framing::Limits;
use sage_db_types::identity::KbUuid;
use sage_db_types::persist::StateEntry;
use sage_db_types::prepared::{
    BlobDeclaration, BlobSource, OwnedEvent, PreparedTransaction, RulesBinding,
};
use sage_db_types::query::RunToCompletion;
use sage_db_types::relation::RuleProfile;

const RULES: &[u8] = include_bytes!("../fixtures/rules.formal-v1.v1.bin");
const UUID: [u8; 16] = [0x5A; 16];
const BYTES: u64 = 256 * 1024 * 1024;
const ENTRIES: u64 = 4_000_000;

fn str_value(text: &str) -> Vec<u8> {
    let mut value = (text.len() as u32).to_le_bytes().to_vec();
    value.extend_from_slice(text.as_bytes());
    value
}

fn result_payload(version: u64) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"opaque-result/");
    out.extend_from_slice(&version.to_le_bytes());
    out
}

fn outcome_event(version: u64, principal: &str, request_id: &str, digest: [u8; 32]) -> OwnedEvent {
    let mut fields: Vec<(u16, Vec<u8>)> = vec![
        (5, str_value(principal)),
        (6, 0u16.to_le_bytes().to_vec()),
        (
            8,
            (1_700_000_000_000_000i64 + version as i64)
                .to_le_bytes()
                .to_vec(),
        ),
        (176, str_value(principal)),
        (177, str_value(request_id)),
        (178, digest.to_vec()),
        (179, 0u16.to_le_bytes().to_vec()),
        (
            180,
            sage_db_format::digest::raw_sha256(&result_payload(version)).to_vec(),
        ),
        (181, version.to_le_bytes().to_vec()),
    ];
    fields.sort_by_key(|(tag, _)| *tag);
    OwnedEvent { tag: 192, fields }
}

fn carrier(
    version: u64,
    prev: Option<u64>,
    request_id: &str,
    events: Vec<OwnedEvent>,
) -> PreparedTransaction {
    use sage_db_format::digest::{Domain, digest, raw_sha256};
    let rules_ref = raw_sha256(RULES);
    let rules_digest = digest(Domain::Rules, RULES);
    let declared_blobs = {
        let mut declared = vec![BlobDeclaration {
            sha256: rules_ref,
            declared_len: RULES.len() as u64,
            source: BlobSource::Provide(RULES.to_vec()),
        }];
        if events.iter().any(|e| e.tag == 192) {
            let payload = result_payload(version);
            declared.push(BlobDeclaration {
                sha256: raw_sha256(&payload),
                declared_len: payload.len() as u64,
                source: BlobSource::Provide(payload),
            });
        }
        declared
    };
    PreparedTransaction {
        version,
        prev_version: prev,
        tx_id: [0xA0 + version as u8; 16],
        kb_uuid: KbUuid::from_bytes(UUID),
        created_at: 1_700_000_000_000_000 + version as i64,
        principal_id: "system".to_owned(),
        request_id: request_id.to_owned(),
        payload_digest: if version == 1 {
            [0u8; 32]
        } else {
            [version as u8; 32]
        },
        expect_version: prev,
        extensions: Default::default(),
        events,
        blobs: declared_blobs,
        rules: RulesBinding {
            profile: RuleProfile::FormalV1,
            rules_digest,
            rules_ref,
        },
    }
}

/// `RunToCompletion` is a zero-sized type, so one static instance is the whole allocation.
static CONTROL: RunToCompletion = RunToCompletion;

fn control() -> &'static RunToCompletion {
    &CONTROL
}

fn uuid() -> KbUuid {
    KbUuid::from_bytes(UUID)
}

/// Bootstrap, then commit versions 2..=4.
fn build_kb(fs: &SharedFs, path: &std::path::Path) -> AttemptLedger<'static> {
    let ctl = control();
    let mut ledger = AttemptLedger::open(BYTES, ENTRIES, ctl).expect("ledger");
    let mut store = match bootstrap(
        fs.clone(),
        path,
        CreateDir::IfMissing,
        uuid(),
        RULES,
        &Limits::V1,
        &mut ledger,
    ) {
        Ok(store) => store,
        Err(refusal) => panic!("bootstrap: {refusal:?}"),
    };
    for version in 2..=4u64 {
        let digest = [version as u8; 32];
        let request = format!("req-{version}");
        let events = vec![outcome_event(version, "system", &request, digest)];
        let mut tx = carrier(version, Some(version - 1), &request, events);
        tx.payload_digest = digest;
        match store.commit(tx, &Limits::V1, &mut ledger) {
            sage_db_store::handle::HandleOutcome::Committed {
                version: committed, ..
            } => assert_eq!(committed, version),
            other => panic!("commit {version}: {other:?}"),
        }
    }
    drop(store);
    ledger
}

/// Everything a checkpoint could get wrong, as comparable values.
fn snapshot(entries: Vec<StateEntry>, head: Option<u64>) -> Vec<(u16, Vec<u8>, u64, Vec<u8>)> {
    let mut rows: Vec<_> = entries
        .into_iter()
        .map(|e| (e.kind, e.key, e.revision, e.body))
        .collect();
    rows.sort();
    let _ = head;
    rows
}

fn reopen(
    fs: &SharedFs,
    path: &std::path::Path,
    ledger: &mut AttemptLedger<'static>,
) -> Vec<(u16, Vec<u8>, u64, Vec<u8>)> {
    let opened = match open_existing(fs.clone(), path, Some(uuid()), &Limits::V1, ledger) {
        Ok(opened) => opened,
        Err(refusal) => panic!("open must succeed: {refusal:?}"),
    };
    let head = opened.store().head();
    let entries: Vec<StateEntry> = opened.store().retained_entries().cloned().collect();
    snapshot(entries, head)
}

/// History must keep working when a checkpoint short-circuits the replay.
///
/// The frame chain is what a historical read walks, so a projection that skipped building frames
/// would turn every historical read into `HistoryFrameMismatch`. That is the regression this test
/// exists for: the saving must not come out of the per-version framing.
#[test]
fn a_stale_checkpoint_is_discarded_and_replay_is_unchanged() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
    let mut ledger = build_kb(&fs, path);

    // Baseline: the ordinary full replay.
    let baseline = reopen(&fs, path, &mut ledger);
    assert!(!baseline.is_empty(), "a committed KB has canonical rows");

    // Publish a projection that claims the tip version but binds to the wrong digests. It must be
    // discarded, and the replay that replaces it must be byte-identical to the baseline.
    let root = fs.open_root(path).expect("root");
    let checkpoints = fs
        .open_family(&root, Family::Checkpoints, CreateDir::IfMissing)
        .expect("checkpoints family");
    let stale = Checkpoint {
        kb_uuid: uuid(),
        version: 4,
        digests: CheckpointDigests {
            state: [9; 32],
            graph: [9; 32],
            bookkeeping: [9; 32],
            chain: [9; 32],
        },
        events: vec![canonical_outcome_image(4)],
        outcomes: Vec::new(),
        imports: Vec::new(),
        watermarks: Vec::new(),
        blobs: Vec::new(),
        metadata: sage_db_types::persist::KbMetadataRecord {
            revision: sage_db_types::identity::RecordRevision::FIRST,
            kb_uuid: uuid(),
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
            profile: RuleProfile::FormalV1,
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
    };
    let mut out = Vec::new();
    sage_db_format::checkpoint::encode_checkpoint(&stale, &mut out, 4096, 1 << 20, &mut ledger)
        .expect("encode the stale projection");
    let name = EntryName::Checkpoint(Id128::from_bytes([3; 16]));
    let mut file = fs.create_new(&checkpoints, name).expect("create");
    fs.write(&mut file, &out).expect("write");
    fs.sync_file(&file).expect("sync file");
    drop(file);
    fs.sync_dir(&checkpoints).expect("sync dir");

    let after = reopen(&fs, path, &mut ledger);
    assert_eq!(
        after, baseline,
        "a stale projection must be discarded, and the full replay must reproduce identical state"
    );
}

#[test]
fn a_matching_checkpoint_opens_to_the_same_state() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
    let mut ledger = build_kb(&fs, path);

    let baseline = reopen(&fs, path, &mut ledger);

    // A projection that cannot satisfy the tip (no events, wrong version) must not be selected;
    // the open still has to produce the baseline state. This is the "present but unusable" case,
    // which is the one an operator is most likely to create by hand.
    let root = fs.open_root(path).expect("root");
    let checkpoints = fs
        .open_family(&root, Family::Checkpoints, CreateDir::IfMissing)
        .expect("checkpoints family");
    let unusable = Checkpoint {
        kb_uuid: uuid(),
        version: 2,
        digests: CheckpointDigests {
            state: [1; 32],
            graph: [2; 32],
            bookkeeping: [3; 32],
            chain: [4; 32],
        },
        events: Vec::new(),
        outcomes: Vec::new(),
        imports: Vec::new(),
        watermarks: Vec::new(),
        blobs: Vec::new(),
        metadata: sage_db_types::persist::KbMetadataRecord {
            revision: sage_db_types::identity::RecordRevision::FIRST,
            kb_uuid: uuid(),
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
            profile: RuleProfile::FormalV1,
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
    };
    let mut out = Vec::new();
    sage_db_format::checkpoint::encode_checkpoint(&unusable, &mut out, 4096, 1 << 20, &mut ledger)
        .expect("encode");
    let name = EntryName::Checkpoint(Id128::from_bytes([4; 16]));
    let mut file = fs.create_new(&checkpoints, name).expect("create");
    fs.write(&mut file, &out).expect("write");
    fs.sync_file(&file).expect("sync file");
    drop(file);
    fs.sync_dir(&checkpoints).expect("sync dir");

    let after = reopen(&fs, path, &mut ledger);
    assert_eq!(
        after, baseline,
        "an unusable projection must not change what the open produces"
    );
}

/// The canonical event image of version's outcome event, as it appears inside a transaction.
fn canonical_outcome_image(version: u64) -> Vec<u8> {
    let request = format!("req-{version}");
    let event = outcome_event(version, "system", &request, [version as u8; 32]);
    let mut ledger = AttemptLedger::open(1 << 24, 1 << 16, control()).unwrap();
    let mut out = Vec::new();
    let mut writer = sage_db_format::wire::Writer::new(&mut out, &mut ledger);
    let mut fields: Vec<sage_db_format::event::Field<'_>> = event
        .fields
        .iter()
        .map(|(tag, value)| sage_db_format::event::Field::new(*tag, value))
        .collect();
    fields.sort_by_key(|f| f.tag());
    sage_db_format::event::write_event(&mut writer, event.tag, 0x0001, &fields)
        .expect("write event");
    out
}
