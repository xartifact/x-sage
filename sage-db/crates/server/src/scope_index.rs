//! Publication-local directory of scoped live terms. Entries point into the
//! authoritative store, so the directory never copies bodies or term metadata.
use crate::activation::decode_component;
use crate::http::Failure;
use sage_db_protocol::generated::ErrorCode;
use sage_db_store::fold::FoldedRecord;
use sage_db_store::fs::FileSystem;
use sage_db_store::handle::Store;
use sage_db_store::lease::{AttemptLedger, LeaseLedger, OwnedReservation};
use sage_db_store::view::{
    KbMetadataReadError, RecordLookup, RecordReadError, RecordScanError, ViewBasis,
};
use sage_db_types::framing::Refusal;
use sage_db_types::ledger::SharedLedger;
use sage_db_types::persist::{MAX_SCOPE_BYTES, RecordKey, TermRecord, valid_term_scope};
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Scope<'a> {
    pub(crate) scope: &'a str,
    #[serde(rename = "scopeMode")]
    mode: &'static str,
}

impl<'a> Scope<'a> {
    pub(crate) fn parse(query: &str, buf: &'a mut [u8]) -> Result<Option<Self>, Failure> {
        let mut path = None;
        let mut mode = None;
        for field in query.split('&') {
            let (key, value) = field.split_once('=').unwrap_or((field, ""));
            let slot = match key {
                "scope" => &mut path,
                "scopeMode" => &mut mode,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(Failure::bad("duplicate scope parameter"));
            }
        }
        let Some(raw) = path else {
            return if mode.is_some() {
                Err(Failure::bad("scopeMode requires scope"))
            } else {
                Ok(None)
            };
        };
        let scope = decode_component(raw, buf, true)?;
        if !valid_term_scope(scope) {
            return Err(Failure::bad("invalid scope"));
        }
        let mut mode_buf = [0; 8];
        let mode = match mode
            .map(|raw| decode_component(raw, &mut mode_buf, true))
            .transpose()?
        {
            Some("exact") => "exact",
            None | Some("subtree") => "subtree",
            _ => return Err(Failure::bad("invalid scopeMode")),
        };
        Ok(Some(Self { scope, mode }))
    }
}

pub(crate) const PATH_BYTES: usize = MAX_SCOPE_BYTES as usize;

fn not_ready() -> Failure {
    Failure::new(
        "503 Service Unavailable",
        ErrorCode::Budget,
        "INDEX_NOT_READY",
    )
}

pub(crate) fn check_kb(
    store: &Store<impl FileSystem>,
    kb: Option<&str>,
    basis: ViewBasis,
    ledger: &mut dyn SharedLedger,
) -> Result<(), Failure> {
    let (meta, seen) = store.kb_metadata(ledger).map_err(|e| match e {
        KbMetadataReadError::Refused(r) => Failure::refused(r),
        _ => Failure::internal(),
    })?;
    if seen != basis {
        return Err(Failure::internal());
    }
    if kb.is_some_and(|slug| slug != meta.slug) {
        return Err(Failure::new(
            "404 Not Found",
            ErrorCode::InvalidArgument,
            "Unknown knowledge base",
        ));
    }
    Ok(())
}

pub(crate) fn record<'a>(
    store: &'a Store<impl FileSystem>,
    basis: ViewBasis,
    key: RecordKey,
    ledger: &mut dyn SharedLedger,
) -> Result<&'a FoldedRecord, Failure> {
    match store.record(key, ledger) {
        Ok(RecordLookup::Found {
            record,
            basis: seen,
        }) if seen == basis => Ok(record),
        Err(RecordReadError::Refused(r)) => Err(Failure::refused(r)),
        _ => Err(Failure::internal()),
    }
}

struct Entry {
    path: String,
    key: RecordKey,
}

#[derive(Default)]
pub(crate) struct ScopeIndex {
    basis: Option<ViewBasis>,
    entries: Vec<Entry>,
    _lease: Option<OwnedReservation>,
}

impl ScopeIndex {
    pub(crate) fn prepare(
        &mut self,
        store: &Store<impl FileSystem>,
        basis: ViewBasis,
        ledger: &mut AttemptLedger<'_>,
    ) -> Result<(), Failure> {
        self.refresh(basis, ledger, |entries, work| {
            store
                .scan_identified_records(work, |row, work| {
                    if let FoldedRecord::Term(term) = row {
                        add_term(entries, term, work)?;
                    }
                    Ok(())
                })
                .map_err(|e| match e {
                    RecordScanError::Visitor(err) => err,
                    RecordScanError::Read(RecordReadError::Refused(Refusal::Budget(_))) => {
                        not_ready()
                    }
                    RecordScanError::Read(RecordReadError::Refused(r)) => Failure::refused(r),
                    _ => Failure::internal(),
                })
        })
    }

    fn refresh(
        &mut self,
        basis: ViewBasis,
        ledger: &mut AttemptLedger<'_>,
        scan: impl FnOnce(&mut Vec<Entry>, &mut dyn SharedLedger) -> Result<ViewBasis, Failure>,
    ) -> Result<(), Failure> {
        if self.basis == Some(basis) {
            return Ok(());
        }
        *self = Self::default();
        let mut entries = Vec::new();
        if scan(&mut entries, ledger)? != basis {
            return Err(Failure::internal());
        }
        let count = entries.len() as u64;
        ledger
            .try_charge_entries(count * (1 + u64::from(count.max(1).ilog2())))
            .map_err(|_| not_ready())?;
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        ledger
            .checkpoint()
            .map_err(|stop| Failure::refused(Refusal::Stopped(stop)))?;
        let retained = entries.capacity() * size_of::<Entry>()
            + entries.iter().map(|e| e.path.capacity()).sum::<usize>();
        let lease = ledger
            .adopt_retained(retained as u64)
            .map_err(|_| Failure::internal())?;
        *self = Self {
            basis: Some(basis),
            entries,
            _lease: Some(lease),
        };
        Ok(())
    }

    pub(crate) fn keys(&self, filter: Scope<'_>) -> impl Iterator<Item = RecordKey> + '_ {
        let entries = &self.entries;
        let exact_start = entries.partition_point(|e| e.path.as_str() < filter.scope);
        let exact_end = entries.partition_point(|e| e.path.as_str() <= filter.scope);
        // The byte after '.' is '/'. The half-open interval [path., path/)
        // contains precisely the complete-segment descendants, even when a
        // sibling like "science-fiction" sorts between parent and descendants.
        let descendants = if filter.mode == "subtree" {
            let boundary = |separator| {
                entries.partition_point(|e| {
                    e.path
                        .bytes()
                        .cmp(filter.scope.bytes().chain([separator]))
                        .is_lt()
                })
            };
            &entries[boundary(b'.')..boundary(b'/')]
        } else {
            &[]
        };
        entries[exact_start..exact_end]
            .iter()
            .chain(descendants)
            .map(|e| e.key)
    }
}

fn add_term(
    entries: &mut Vec<Entry>,
    term: &TermRecord,
    ledger: &mut dyn SharedLedger,
) -> Result<(), Failure> {
    let Some(path) = term.scope.as_ref().filter(|_| !term.retired) else {
        return Ok(());
    };
    // The build budget covers associated searchable metadata as well as directory storage.
    let bytes = term.triggers.iter().map(String::len).sum::<usize>()
        + term.slug.len()
        + term.atom.len()
        + path.len();
    ledger.try_charge(bytes as u64).map_err(|_| not_ready())?;
    if entries.len() == entries.capacity() {
        let extra = entries.capacity().max(8);
        ledger
            .try_charge((extra * size_of::<Entry>()) as u64)
            .map_err(|_| not_ready())?;
        entries.try_reserve_exact(extra).map_err(|_| not_ready())?;
    }
    let mut owned = String::new();
    owned
        .try_reserve_exact(path.len())
        .map_err(|_| not_ready())?;
    owned.push_str(path);
    entries.push(Entry {
        path: owned,
        key: term.key,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activation::Projection;
    use crate::test_fixture::Chain;
    use sage_db_types::identity::{KbUuid, KbVersion};
    use sage_db_types::query::RunToCompletion;
    use sage_db_types::snapshot::{RecordRef, SnapshotView};

    fn ledger() -> AttemptLedger<'static> {
        AttemptLedger::open(4 << 20, 100_000, &RunToCompletion).unwrap()
    }

    fn basis(kb: u8, digest: u8) -> ViewBasis {
        ViewBasis {
            kb_uuid: KbUuid::from_bytes([kb; 16]),
            version: KbVersion::new(3),
            manifest_sha256: [digest; 32],
        }
    }

    fn build(
        cache: &mut ScopeIndex,
        basis: ViewBasis,
        chain: &Chain,
        ledger: &mut AttemptLedger<'_>,
    ) -> Result<(), Failure> {
        cache.refresh(basis, ledger, |entries, work| {
            for term in &chain.terms {
                add_term(entries, term, work)?;
            }
            Ok(basis)
        })
    }

    #[test]
    fn parses_modes_and_validates_decoded_path() {
        let mut buf = [0; PATH_BYTES];
        for bad in [
            "scopeMode=exact",
            "scope",
            "scope=a&scope=b",
            "scope=a&scopeMode=exact&scopeMode=subtree",
            "scope=x&scopeMode=",
            "scope=x&scopeMode=other",
            "scope=a%2E.b",
            "scope=",
            "scope=A",
            "scope=a+b",
        ] {
            assert!(Scope::parse(bad, &mut buf).is_err(), "{bad}");
        }
        let filter = Scope::parse("scope=a%2Eb", &mut buf)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!((filter.scope, filter.mode), ("a.b", "subtree"));
        assert!(Scope::parse("q=term", &mut buf).ok().unwrap().is_none());
    }

    #[test]
    fn publication_identity_and_failed_rebuild_never_reuse_stale_keys() {
        let mut chain = Chain::depends_on(1, 1);
        chain.terms[0].scope = Some("root".into());
        let exact = Scope {
            scope: "root",
            mode: "exact",
        };
        let mut cache = ScopeIndex::default();
        let mut work = ledger();
        let first = basis(1, 1);
        build(&mut cache, first, &chain, &mut work).ok().unwrap();
        cache
            .refresh(first, &mut work, |_, _| panic!("hit must not scan"))
            .ok()
            .unwrap();
        assert_eq!(cache.keys(exact).count(), 1);
        chain.terms[1].scope = Some("root".into());
        let replacement = basis(1, 2);
        let mut tiny = AttemptLedger::open(1, 100, &RunToCompletion).unwrap();
        assert_eq!(
            build(&mut cache, replacement, &chain, &mut tiny)
                .err()
                .unwrap()
                .message(),
            "INDEX_NOT_READY"
        );
        assert!(cache.basis.is_none());
        build(&mut cache, replacement, &chain, &mut work)
            .ok()
            .unwrap();
        assert_eq!(cache.keys(exact).count(), 2);
        chain.terms[0].retired = true;
        build(&mut cache, basis(2, 2), &chain, &mut work)
            .ok()
            .unwrap();
        assert_eq!(cache.keys(exact).collect::<Vec<_>>(), [chain.terms[1].key]);
    }

    #[test]
    fn warm_empty_and_small_scopes_fit_a_32_kib_projection_budget() {
        let mut chain = Chain::depends_on(1, 2);
        chain.terms[0].scope = Some("science".into());
        let basis = basis(1, 1);
        let mut cache = ScopeIndex::default();
        build(&mut cache, basis, &chain, &mut ledger())
            .ok()
            .unwrap();
        for (scope, expected) in [("missing", 0), ("science", 1)] {
            let mut warm = AttemptLedger::open(32 << 10, 512, &RunToCompletion).unwrap();
            cache
                .refresh(basis, &mut warm, |_, _| panic!("unexpected cold rebuild"))
                .ok()
                .unwrap();
            let view = chain.view();
            let graph = Projection::scoped(
                view.graph(),
                |key, _| {
                    assert_eq!(key, chain.terms[0].key);
                    Ok(RecordRef::Term(&chain.terms[0]))
                },
                cache.keys(Scope {
                    scope,
                    mode: "exact",
                }),
                &mut warm,
            )
            .ok()
            .unwrap();
            assert_eq!(graph.nodes.len(), expected);
            assert!(graph.edges.is_empty());
        }
    }

    #[test]
    fn subtree_reads_only_selected_terms_and_internal_assertions() {
        let mut chain = Chain::depends_on(1, 5);
        for (term, scope) in chain.terms.iter_mut().zip([
            Some("science"),
            Some("science.lab"),
            Some("science.lab.a"),
            Some("science-fiction"),
            None,
            Some("science2"),
        ]) {
            term.scope = scope.map(str::to_owned);
        }
        let mut cache = ScopeIndex::default();
        let mut work = ledger();
        build(&mut cache, basis(1, 1), &chain, &mut work)
            .ok()
            .unwrap();
        for (mode, size) in [("exact", 1), ("subtree", 3)] {
            let mut reads = Vec::new();
            let view = chain.view();
            let graph = Projection::scoped(
                view.graph(),
                |key, _| {
                    reads.push(key);
                    chain
                        .terms
                        .iter()
                        .find(|t| t.key == key)
                        .map(RecordRef::Term)
                        .or_else(|| {
                            chain
                                .assertions
                                .iter()
                                .find(|e| e.key == key)
                                .map(RecordRef::Assertion)
                        })
                        .ok_or_else(Failure::internal)
                },
                cache.keys(Scope {
                    scope: "science",
                    mode,
                }),
                &mut work,
            )
            .ok()
            .unwrap();
            assert_eq!(graph.nodes.len(), size);
            assert_eq!(graph.edges.len(), size - 1);
            assert_eq!(reads.len(), 2 * size - 1);
            for (i, edge) in graph.edges.iter().enumerate() {
                assert_eq!((edge.from, edge.target), (i, i + 1));
            }
        }
        let absent = Scope {
            scope: "absent",
            mode: "subtree",
        };
        assert_eq!(cache.keys(absent).count(), 0);
    }
}
