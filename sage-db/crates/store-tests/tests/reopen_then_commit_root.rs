//! After a reopen, the first commit must still publish a root a rebuild agrees with.
//!
//! A reopen does not materialise a Merkle tree today, so the first commit after it starts from
//! nothing and must fall back to a full build. If it instead inserted only its own entries into
//! an empty tree, the published root would describe one record instead of the whole set — and the
//! next reopen would reject it as `StateDigestMismatch`. This test exists because the incremental
//! path made that failure reachable.

#[path = "support/shared_fs.rs"]
mod shared_fs;

use sage_db_format::state_merkle::StateMerkle;
use sage_db_store::init::bootstrap;
use sage_db_store::lease::AttemptLedger;
use sage_db_store::open::open_existing;
use sage_db_store_tests::model::fs_model::{ModelCapabilities, ModelFileSystem};
use shared_fs::SharedFs;

use sage_db_types::framing::Limits;
use sage_db_types::identity::KbUuid;
use sage_db_types::persist::StateEntry;
use sage_db_types::prepared::{
    BlobDeclaration, BlobSource, OwnedEvent, PreparedTransaction, RulesBinding,
};
use sage_db_types::query::{ControlStop, QueryControl, RunToCompletion};
use sage_db_types::relation::RuleProfile;

const RULES: &[u8] = include_bytes!("../fixtures/rules.formal-v1.v1.bin");
const UUID: [u8; 16] = [0x5A; 16];
static CONTROL: RunToCompletion = RunToCompletion;

struct Open;

impl sage_db_types::ledger::SharedLedger for Open {
    fn try_charge(&mut self, _b: u64) -> Result<(), sage_db_types::ledger::BudgetError> {
        Ok(())
    }
    fn try_charge_entries(&mut self, _c: u64) -> Result<(), sage_db_types::ledger::BudgetError> {
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<(), ControlStop> {
        RunToCompletion.checkpoint()
    }
}

fn ledger() -> AttemptLedger<'static> {
    AttemptLedger::open(1 << 32, 1 << 24, &CONTROL).expect("ledger")
}

fn str_value(text: &str) -> Vec<u8> {
    let mut v = (text.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(text.as_bytes());
    v
}

fn result_payload(version: u64) -> Vec<u8> {
    let mut out = b"opaque-result/".to_vec();
    out.extend_from_slice(&version.to_le_bytes());
    out
}

fn outcome_event(version: u64) -> OwnedEvent {
    let mut fields: Vec<(u16, Vec<u8>)> = vec![
        (5, str_value("system")),
        (6, 0u16.to_le_bytes().to_vec()),
        (
            8,
            (1_700_000_000_000_000i64 + version as i64)
                .to_le_bytes()
                .to_vec(),
        ),
        (176, str_value("system")),
        (177, str_value(&format!("req-{version}"))),
        (178, vec![version as u8; 32]),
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

fn carrier(version: u64, prev: Option<u64>) -> PreparedTransaction {
    use sage_db_format::digest::{Domain, digest, raw_sha256};
    let rules_ref = raw_sha256(RULES);
    let mut blobs = vec![BlobDeclaration {
        sha256: rules_ref,
        declared_len: RULES.len() as u64,
        source: BlobSource::Provide(RULES.to_vec()),
    }];
    if version > 1 {
        let payload = result_payload(version);
        blobs.push(BlobDeclaration {
            sha256: raw_sha256(&payload),
            declared_len: payload.len() as u64,
            source: BlobSource::Provide(payload),
        });
    }
    PreparedTransaction {
        version,
        prev_version: prev,
        tx_id: [0xA0u8.wrapping_add(version as u8); 16],
        kb_uuid: KbUuid::from_bytes(UUID),
        created_at: 1_700_000_000_000_000 + version as i64,
        principal_id: "system".to_owned(),
        request_id: format!("req-{version}"),
        payload_digest: if version == 1 {
            [0u8; 32]
        } else {
            [version as u8; 32]
        },
        expect_version: prev,
        extensions: Default::default(),
        events: if version == 1 {
            Vec::new()
        } else {
            vec![outcome_event(version)]
        },
        blobs,
        rules: RulesBinding {
            profile: RuleProfile::FormalV1,
            rules_digest: digest(Domain::Rules, RULES),
            rules_ref,
        },
    }
}

/// Build a KB with `count` ordinary commits and return the shared filesystem and path.
fn build(fs: &SharedFs, path: &std::path::Path, count: u64) {
    let mut l = ledger();
    let mut store = bootstrap(
        fs.clone(),
        path,
        sage_db_store::fs::CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut l,
    )
    .expect("bootstrap");
    for version in 2..=count {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }
}

#[test]
fn a_commit_after_reopen_publishes_the_whole_set_root() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
    build(&fs, path, 3);

    // Reopen: this is the path that may leave the handle without a materialised tree.
    let mut l = ledger();
    let opened = match open_existing(
        fs.clone(),
        path,
        Some(KbUuid::from_bytes(UUID)),
        &Limits::V1,
        &mut l,
    ) {
        Ok(opened) => opened,
        Err(refusal) => panic!("reopen: {refusal:?}"),
    };
    let mut store = opened.into_store();
    assert_eq!(store.head(), Some(3));

    // The first commit after a reopen must publish a root over the WHOLE set, not just its own
    // entries: an empty starting tree plus one insertion would describe one record.
    match store.commit(carrier(4, Some(3)), &Limits::V1, &mut l) {
        sage_db_store::handle::HandleOutcome::Committed { .. } => {}
        other => panic!("commit after reopen: {other:?}"),
    }
    let maintained = store
        .maintained_state_root()
        .expect("a commit leaves a maintained root");
    let entries: Vec<StateEntry> = store.retained_entries().cloned().collect();
    // These commits carry only a recorded outcome, so the set is the two genesis singletons —
    // small, but enough: what matters is that the root covers the set the handle serves rather
    // than only what this commit wrote.
    assert!(
        !entries.is_empty(),
        "the handle must serve the genesis singletons after a reopen"
    );
    let rebuilt = StateMerkle::build(&entries, &mut Open).expect("rebuild").root();
    assert_eq!(
        maintained, rebuilt,
        "a commit after reopen must publish the whole set's root"
    );

    // And the resulting root must still open: the real consequence of getting this wrong.
    drop(store);
    match open_existing(
        fs.clone(),
        path,
        Some(KbUuid::from_bytes(UUID)),
        &Limits::V1,
        &mut l,
    ) {
        Ok(_) => {}
        Err(refusal) => panic!("the root this commit published must open: {refusal:?}"),
    }
}
