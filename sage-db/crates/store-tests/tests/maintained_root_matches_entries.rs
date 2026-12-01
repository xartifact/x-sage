//! The maintained incremental root must describe exactly the handle's own record set.
//!
//! Wiring a tree into the commit path is only useful if it agrees with the records the handle
//! serves. A tree that drifted would publish a root nothing else agrees with, and the equality
//! checked here is what makes the incremental maintenance trustworthy at all.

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

struct Open;

impl sage_db_types::ledger::SharedLedger for Open {
    fn try_charge(&mut self, _bytes: u64) -> Result<(), sage_db_types::ledger::BudgetError> {
        Ok(())
    }
    fn try_charge_entries(
        &mut self,
        _count: u64,
    ) -> Result<(), sage_db_types::ledger::BudgetError> {
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<(), ControlStop> {
        RunToCompletion.checkpoint()
    }
}

fn str_value(text: &str) -> Vec<u8> {
    let mut value = (text.len() as u32).to_le_bytes().to_vec();
    value.extend_from_slice(text.as_bytes());
    value
}

fn result_payload(version: u64) -> Vec<u8> {
    let mut out = b"opaque-result/".to_vec();
    out.extend_from_slice(&version.to_le_bytes());
    out
}

fn outcome_event(version: u64, digest: [u8; 32]) -> OwnedEvent {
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
            vec![outcome_event(version, [version as u8; 32])]
        },
        blobs,
        rules: RulesBinding {
            profile: RuleProfile::FormalV1,
            rules_digest: digest(Domain::Rules, RULES),
            rules_ref,
        },
    }
}

#[test]
fn the_maintained_root_agrees_with_the_served_entries() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
    static CONTROL: RunToCompletion = RunToCompletion;
    let mut ledger = AttemptLedger::open(1 << 32, 1 << 24, &CONTROL).expect("ledger");

    let mut store = bootstrap(
        fs.clone(),
        path,
        sage_db_store::fs::CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut ledger,
    )
    .expect("bootstrap");

    // Two ordinary commits, so the second one starts from an existing root rather than an empty
    // tree: that is the path incremental maintenance has to get right.
    for version in 2..=3u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut ledger) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }

    let maintained = store
        .maintained_state_root()
        .expect("a committed handle maintains a root");
    let entries: Vec<StateEntry> = store.retained_entries().cloned().collect();
    assert!(!entries.is_empty(), "the handle serves records");

    // Rebuild independently from exactly what the handle serves.
    let mut independent = Open;
    let expected = StateMerkle::build(&entries, &mut independent)
        .expect("rebuild")
        .root();
    assert_eq!(
        maintained, expected,
        "the maintained root must describe the handle's own record set"
    );

    // And it must survive a reopen along the same path a reader would take.
    let head = store.head();
    drop(store);
    let reopened = match open_existing(fs, path, Some(KbUuid::from_bytes(UUID)), &Limits::V1, &mut ledger) {
        Ok(opened) => opened,
        Err(refusal) => panic!("reopen: {refusal:?}"),
    };
    assert_eq!(reopened.store().head(), head, "the reopen recovers the same head");
}
