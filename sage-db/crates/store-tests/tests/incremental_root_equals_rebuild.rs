//! The incrementally maintained root must equal one rebuilt from the whole served set.
//!
//! A commit updates only the entries it wrote; a reopen rebuilds from everything. If those two
//! diverge, a KB opens with `StateDigestMismatch` after any commit — the exact failure that
//! appeared when the tree was first wired in. This is the test that keeps the cheap path honest.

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
        (8, (1_700_000_000_000_000i64 + version as i64).to_le_bytes().to_vec()),
        (176, str_value("system")),
        (177, str_value(&format!("req-{version}"))),
        (178, vec![version as u8; 32]),
        (179, 0u16.to_le_bytes().to_vec()),
        (180, sage_db_format::digest::raw_sha256(&result_payload(version)).to_vec()),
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
        payload_digest: if version == 1 { [0u8; 32] } else { [version as u8; 32] },
        expect_version: prev,
        extensions: Default::default(),
        events: if version == 1 { Vec::new() } else { vec![outcome_event(version)] },
        blobs,
        rules: RulesBinding {
            profile: RuleProfile::FormalV1,
            rules_digest: digest(Domain::Rules, RULES),
            rules_ref,
        },
    }
}

#[test]
fn every_commit_leaves_a_root_that_a_rebuild_agrees_with() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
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

    // Several commits, checking after each: the maintained root must match a rebuild from the
    // records the handle serves. Checking only the last one would miss a drift that a later
    // commit happened to overwrite.
    for version in 2..=5u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
        let maintained = store
            .maintained_state_root()
            .unwrap_or_else(|| panic!("commit {version} left no maintained root"));
        let entries: Vec<StateEntry> = store.retained_entries().cloned().collect();
        let rebuilt = StateMerkle::build(&entries, &mut Open)
            .expect("rebuild")
            .root();
        assert_eq!(
            maintained, rebuilt,
            "after commit {version} the maintained root must equal a rebuild from the served records"
        );
    }
}
