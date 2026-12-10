//! Test-only fixtures for the legacy projections that evaluate the fact engine.
//!
//! The activation and visualiser projections each walk the whole published graph and
//! ask the canonical evaluator one question per source. Exercising that walk needs a
//! `SnapshotView` and a sorted display projection, but not a durable Store: the
//! interesting contract is how the *request's* cumulative budget is spent across
//! many solves, and that is independent of where the graph bytes came from.
//!
//! So this module plays two roles:
//!
//! * [`Chain`] builds a graph of independent `depends-on` chains, which is the
//!   cheapest shape that still makes the projections do their real per-source work
//!   (a source with an outgoing premise, a transitive closure and a proof witness);
//! * [`View`] is a [`SnapshotView`] over one [`ValidatedGraph`], so a test can hand
//!   the projection the same object the runtime hands it.
//!
//! Nothing here is compiled outside `cargo test`; the runtime never sees it.

use sage_db_query::ValidatedGraph;
use sage_db_types::budget::Budget;
use sage_db_types::confidence::Confidence;
use sage_db_types::digest::{Digest, GraphDigest, RulesDigest};
use sage_db_types::graph::SnapshotId;
use sage_db_types::identity::{KbUuid, KbVersion, RecordRevision, TermId};
use sage_db_types::layer::SemanticLayer;
use sage_db_types::persist::{
    ActorOrigin, AssertionRecordFull, CommonFields, Extensions, RecordKey, RecordKind, TermRecord,
    TermSource,
};
use sage_db_types::relation::{RelationId, RuleProfile, RuleSet};
use sage_db_types::snapshot::{
    CommittedRules, ReadRefusal, RecordRef, RecordView, ScanError, SnapshotFamily, SnapshotView,
};
use sage_db_types::{AssertionId, AssertionRecord, BaseGraph, TermMeta};

const KB: KbUuid = KbUuid::from_bytes([0x11; 16]);

fn rules(profile: RuleProfile) -> CommittedRules {
    CommittedRules {
        profile,
        rules_digest: RulesDigest::new(Digest::from_bytes([0x22; 32])),
        rules_ref: Digest::from_bytes([0x44; 32]),
    }
}

fn snapshot(profile: RuleProfile) -> SnapshotId {
    SnapshotId {
        kb_uuid: KB,
        version: KbVersion::new(1),
        rules: RuleSet::from_trusted_parts(
            profile,
            RulesDigest::new(Digest::from_bytes([0x22; 32])),
        ),
        graph_digest: GraphDigest::new(Digest::from_bytes([0x33; 32])),
    }
}

fn common() -> CommonFields {
    CommonFields {
        recorded_by: None,
        actor_origin: ActorOrigin::Unavailable,
        reason: None,
        created_at: 0,
        updated_at: None,
    }
}

fn term_record(id: u32, layer: SemanticLayer, slug: &str) -> TermRecord {
    TermRecord {
        scope: None,
        key: RecordKey::term(id),
        revision: RecordRevision::FIRST,
        retired: false,
        slug: slug.to_owned(),
        atom: format!("chain term {slug}"),
        layer,
        domains: Vec::new(),
        source: TermSource::Personal,
        confidence: Confidence::Confirmed,
        triggers: Vec::new(),
        body_ref: [0; 32],
        common: common(),
        legacy_id: None,
        legacy_source_path: None,
        legacy_content_digest: None,
        legacy_source_file_digest: None,
        legacy_source_revision: None,
        extensions: Extensions::new(),
        changed_fields: None,
    }
}

/// One authored assertion of the fixture, as `(from id, relation, to id)`.
type FixtureEdge = (u32, RelationId, u32);

/// Independent `depends-on` chains, as the workload the public semantic graph sees.
pub(crate) struct Chain {
    pub(crate) terms: Vec<TermRecord>,
    pub(crate) assertions: Vec<AssertionRecordFull>,
    /// The same graph the runtime would read from the store, wrapped so a whole-graph
    /// validation can be recorded on it.
    pub(crate) validated: ValidatedGraph,
    pub(crate) rules: CommittedRules,
}

impl Chain {
    /// `chains` disconnected `links`-edge `depends-on` chains.
    ///
    /// Term ids start at 1 so no id is mistaken for "absent", and slugs sort in
    /// chain order, which is the order both projections display.
    pub(crate) fn depends_on(chains: usize, links: usize) -> Self {
        let per_chain = links + 1;
        let mut terms = Vec::new();
        let mut edges = Vec::new();
        let id = |chain: usize, step: usize| {
            u32::try_from(chain * per_chain + step + 1).expect("fixture id")
        };
        for chain in 0..chains {
            for step in 0..per_chain {
                terms.push((SemanticLayer::L1, format!("c{chain:03}-{step:02}")));
            }
            for step in 0..links {
                edges.push((id(chain, step), RelationId::DependsOn, id(chain, step + 1)));
            }
        }
        let spec: Vec<(SemanticLayer, String)> = terms;
        Self::build(&spec, &edges)
    }

    /// One terminal `depends-on` pair plus a layer-direction violation of its own.
    ///
    /// Every source is terminal, so a display prefilter skips every source: this is the
    /// shape that would let a pruning route answer without ever validating. The
    /// `is-a` from L1 to L2 violates the legacy layer rule, so the publication must
    /// still be refused.
    pub(crate) fn terminal_pair_with_layer_violation() -> Self {
        Self::build(
            &[
                (SemanticLayer::L1, "quiet-a".to_owned()),
                (SemanticLayer::L1, "quiet-b".to_owned()),
                (SemanticLayer::L1, "broken-a".to_owned()),
                (SemanticLayer::L2, "broken-b".to_owned()),
            ],
            &[(1, RelationId::DependsOn, 2), (3, RelationId::IsA, 4)],
        )
    }

    fn build(spec: &[(SemanticLayer, String)], edges: &[FixtureEdge]) -> Self {
        let rules = rules(RuleProfile::LegacyV1);
        let terms: Vec<TermRecord> = spec
            .iter()
            .enumerate()
            .map(|(index, (layer, slug))| {
                let id = u32::try_from(index + 1).expect("fixture id");
                term_record(id, *layer, slug)
            })
            .collect();
        let meta: Vec<TermMeta> = terms
            .iter()
            .map(|term| TermMeta {
                id: TermId::new(u32::try_from(term.key.id()).expect("fixture id fits a term id")),
                layer: term.layer,
            })
            .collect();
        let mut assertions = Vec::new();
        let mut native = Vec::new();
        let mut declared = vec![0u32; spec.len() + 1];
        for (from, relation, target) in edges {
            let id = u128::try_from(native.len() + 1).expect("fixture id");
            let order = &mut declared[usize::try_from(*from).expect("fixture id")];
            assertions.push(AssertionRecordFull {
                key: RecordKey::new(RecordKind::Assertion, id),
                revision: RecordRevision::FIRST,
                retracted: false,
                from: RecordKey::term(*from),
                relation: *relation,
                target: RecordKey::term(*target),
                confidence: Confidence::Confirmed,
                declaration_order: *order,
                common: common(),
                legacy_id: None,
                legacy_content_digest: None,
                extensions: Extensions::new(),
                changed_fields: None,
            });
            *order += 1;
            native.push(AssertionRecord {
                id: AssertionId::new(id),
                revision: RecordRevision::FIRST,
                from: TermId::new(*from),
                relation: *relation,
                target: TermId::new(*target),
                confidence: Confidence::Confirmed,
            });
        }
        let graph = BaseGraph::new(snapshot(rules.profile), meta, native, Budget::DEFAULT)
            .expect("fixture graph must be constructible");
        Self {
            terms,
            assertions,
            validated: ValidatedGraph::new(graph),
            rules,
        }
    }

    /// A view over this chain graph, borrowing the wrapped graph it owns.
    pub(crate) fn view(&self) -> View<'_> {
        View {
            validated: &self.validated,
            basis: snapshot(self.rules.profile),
            rules: self.rules,
        }
    }
}

/// One immutable publication, borrowing a [`ValidatedGraph`] as its base graph.
pub(crate) struct View<'a> {
    validated: &'a ValidatedGraph,
    basis: SnapshotId,
    rules: CommittedRules,
}

impl crate::activation::ValidatedView for View<'_> {
    type View = Self;

    fn view(&self) -> &Self::View {
        self
    }

    fn validated(&self) -> &ValidatedGraph {
        self.validated
    }
}

impl SnapshotView for View<'_> {
    fn basis(&self) -> SnapshotId {
        self.basis
    }

    fn rules(&self) -> CommittedRules {
        self.rules
    }

    fn graph(&self) -> &BaseGraph {
        self.validated.graph()
    }

    fn record(
        &self,
        _key: RecordKey,
        _ledger: &mut dyn sage_db_types::ledger::SharedLedger,
    ) -> Result<RecordView<'_>, ReadRefusal> {
        unreachable!("the legacy projections read records only through the graph")
    }

    fn scan_family<'b, E>(
        &'b self,
        _family: SnapshotFamily,
        _ledger: &mut dyn sage_db_types::ledger::SharedLedger,
        _visitor: &mut dyn FnMut(RecordRef<'b>) -> Result<(), E>,
    ) -> Result<(), ScanError<E>> {
        unreachable!("the legacy projections read records only through the graph")
    }
}
