//! A commit at an eligible version must publish a checkpoint, and a reopen must prefer it.
//!
//! Publishing is the half of the checkpoint design that was missing: the format, the reader and
//! the selection logic existed, but nothing ever wrote one, so every open replayed the whole
//! chain. This checks the loop closes — a projection appears where the policy says it should, and
//! a later open selects it instead of replaying.

#[path = "support/shared_fs.rs"]
mod shared_fs;

use sage_db_store::checkpoint::PublishPolicy;
use sage_db_store::fs::{CreateDir, Family, FileSystem};
use sage_db_store::init::bootstrap;
use sage_db_store::lease::AttemptLedger;
use sage_db_store::open::open_existing;
use sage_db_store_tests::model::fs_model::{ModelCapabilities, ModelFileSystem};
use shared_fs::SharedFs;

use sage_db_types::framing::Limits;
use sage_db_types::identity::KbUuid;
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

/// Number of files in `checkpoints/`, or zero when the family does not exist.
fn checkpoint_count(fs: &SharedFs, path: &std::path::Path) -> usize {
    let root = fs.open_root(path).expect("root");
    match fs.open_family(&root, Family::Checkpoints, CreateDir::Never) {
        Ok(dir) => {
            let mut count = 0usize;
            let mut ledger = ledger();
            let mut open = OpenLedger;
            fs.for_each_entry(&dir, &mut ledger, &mut |_name| {
                count += 1;
                sage_db_store::fs::Each::Continue
            })
            .expect("walk");
            let _ = &mut open;
            count
        }
        Err(_) => 0,
    }
}

struct OpenLedger;

impl sage_db_types::ledger::SharedLedger for OpenLedger {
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

#[test]
fn a_commit_at_an_eligible_version_publishes_a_checkpoint() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb");
    let mut l = ledger();
    let mut store = bootstrap(
        fs.clone(),
        path,
        CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut l,
    )
    .expect("bootstrap");

    // The policy measures a distance from the last projection, so the first eligible commit
    // publishes immediately and every window is exactly `interval` wide.
    store.set_checkpoint_policy(PublishPolicy { interval: 2 });

    for version in 2..=4u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }
    let refusal = store.last_checkpoint_refusal().map(str::to_owned);
    drop(store);
    assert!(
        refusal.is_none(),
        "publication must not have failed: {refusal:?}"
    );

    // No projection exists at bootstrap, so version 2 publishes; version 3 is one version later
    // and is not due; version 4 is two later and is.
    assert_eq!(
        checkpoint_count(&fs, path),
        2,
        "one projection for the first commit and one more after the interval, none between"
    );

    // The published projections must not stop the root from opening, and the open must select the
    // newest one rather than replaying from genesis.
    let mut l = ledger();
    let opened = match open_existing(
        fs.clone(),
        path,
        Some(KbUuid::from_bytes(UUID)),
        &Limits::V1,
        &mut l,
    ) {
        Ok(opened) => opened,
        Err(refusal) => panic!("a root with checkpoints must still open: {refusal:?}"),
    };
    assert_eq!(opened.store().head(), Some(4));
    assert!(
        opened.store().replay_started_at().unwrap_or(1) > 1,
        "the open must have used a projection rather than replaying from genesis, got {:?}",
        opened.store().replay_started_at()
    );
}

/// The projection must not merely exist: opening must start from it, and the state it restores
/// must equal a full replay's.
#[test]
fn a_projection_is_selected_and_restores_the_same_state() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb-select");
    let mut l = ledger();
    let mut store = bootstrap(
        fs.clone(),
        path,
        CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut l,
    )
    .expect("bootstrap");
    store.set_checkpoint_policy(PublishPolicy { interval: 2 });
    for version in 2..=4u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }
    // The state the committed handle serves, for comparison after the shortcut open.
    let before: Vec<(u16, Vec<u8>, u64, Vec<u8>)> = store
        .retained_entries()
        .map(|entry| {
            (
                entry.kind,
                entry.key.clone(),
                entry.revision,
                entry.body.clone(),
            )
        })
        .collect();
    drop(store);
    assert!(!before.is_empty(), "the handle serves records");

    let mut l = ledger();
    let opened = match open_existing(
        fs.clone(),
        path,
        Some(KbUuid::from_bytes(UUID)),
        &Limits::V1,
        &mut l,
    ) {
        Ok(opened) => opened,
        Err(refusal) => panic!("open with a projection: {refusal:?}"),
    };
    let started = opened.store().replay_started_at().unwrap_or(1);
    assert!(
        started > 1,
        "the newest projection must be selected, replay started at {started}"
    );
    let after: Vec<(u16, Vec<u8>, u64, Vec<u8>)> = opened
        .store()
        .retained_entries()
        .map(|entry| {
            (
                entry.kind,
                entry.key.clone(),
                entry.revision,
                entry.body.clone(),
            )
        })
        .collect();
    assert_eq!(
        after, before,
        "a projection-restored state must equal the committed one"
    );
}

#[test]
fn publishing_never_runs_when_the_policy_is_off() {
    let fs = SharedFs::new(ModelFileSystem::new(ModelCapabilities::full()));
    let path = std::path::Path::new("/kb-off");
    let mut l = ledger();
    let mut store = bootstrap(
        fs.clone(),
        path,
        CreateDir::IfMissing,
        KbUuid::from_bytes(UUID),
        RULES,
        &Limits::V1,
        &mut l,
    )
    .expect("bootstrap");
    store.set_checkpoint_policy(PublishPolicy::OFF);
    for version in 2..=3u64 {
        match store.commit(carrier(version, Some(version - 1)), &Limits::V1, &mut l) {
            sage_db_store::handle::HandleOutcome::Committed { .. } => {}
            other => panic!("commit {version}: {other:?}"),
        }
    }
    drop(store);
    assert_eq!(
        checkpoint_count(&fs, path),
        0,
        "a disabled policy writes nothing"
    );
}
