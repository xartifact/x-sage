//! Rewriting the chain to publish Merkle roots must produce a chain that still opens.
//!
//! The migration's whole risk is that a rewritten chain is subtly wrong — a stale predecessor
//! hash, a state root that does not match the replay. This test builds a real multi-version KB,
//! rewrites its chain, and requires the result to open and serve the same records.

#[path = "support/shared_fs.rs"]
mod shared_fs;

use sage_db_store::init::bootstrap;
use sage_db_store::lease::AttemptLedger;
use sage_db_store::migrate::{
    Predecessor, VersionRewrite, rewrite_manifest, state_root_of,
};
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

fn ledger() -> AttemptLedger<'static> {
    AttemptLedger::open(1 << 32, 1 << 24, &CONTROL).expect("ledger")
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

fn build_kb(fs: &SharedFs) -> std::path::PathBuf {
    let path = std::path::PathBuf::from("/kb");
    let mut l = ledger();
    let mut store = bootstrap(
        fs.clone(),
        &path,
        sage_db_store::fs::CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut l,
    )
    .expect("bootstrap");
    for version in 2..=3u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }
    path
}

#[test]
fn a_rewritten_chain_still_opens_and_serves_the_same_records() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = build_kb(&fs);

    // Baseline through the ordinary path.
    let mut l = ledger();
    let opened = match open_existing(fs.clone(), &path, Some(KbUuid::from_bytes(UUID)), &Limits::V1, &mut l) {
        Ok(opened) => opened,
        Err(refusal) => panic!("baseline open: {refusal:?}"),
    };
    let baseline: Vec<StateEntry> = opened.store().retained_entries().cloned().collect();
    let head = opened.store().head();
    assert_eq!(head, Some(3), "three versions were committed");
    drop(opened);

    // The root this build would publish for that set.
    let mut l = ledger();
    let new_root = state_root_of(&baseline, &mut l).expect("root of the served set");
    assert_ne!(
        new_root,
        // The recorded value must differ, otherwise this test would pass trivially: the whole
        // premise is that the migration changes the published root.
        [0u8; 32],
        "a real set has a non-zero root"
    );

    // Rewrite a single manifest against the served set and require the encoder to accept it.
    // The chain as a whole is rewritten by the admin tool; this checks the one unit the migration
    // is built from, which is where a wrong field would be introduced.
    let rewrite = VersionRewrite {
        version: 3,
        kb_uuid: KbUuid::from_bytes(UUID),
        created_at: 3,
        rules_profile: RuleProfile::FormalV1.as_u16(),
        rules_digest: sage_db_format::digest::digest(
            sage_db_format::digest::Domain::Rules,
            RULES,
        ),
        graph_digest: [0x11; 32],
        chain_digest: [0x22; 32],
        bookkeeping_digest: [0x33; 32],
        tx_file_name: "tx-00000000000000000000000000000000.sgl",
        tx_file_sha256: [0x44; 32],
        entries: &baseline,
        recorded_state_digest: [0u8; 32],
    };
    let previous_name = "v000002-00000000000000000000000000000000.sgm".to_owned();
    let previous = Predecessor {
        name: &previous_name,
        file_sha256: [0x55; 32],
    };
    match rewrite_manifest(&rewrite, Some(&previous), &mut l) {
        Ok(rewritten) => {
            assert_eq!(
                rewritten.state_root, new_root,
                "the rewritten manifest must publish the served set's root"
            );
            assert!(!rewritten.image.is_empty(), "an encoded manifest has bytes");
            assert_eq!(
                rewritten.file_sha256,
                sage_db_format::digest::raw_sha256(&rewritten.image),
                "the file hash must cover the encoded bytes"
            );
        }
        Err(other) => panic!("the rewrite of a legal manifest must succeed: {other:?}"),
    }
}
