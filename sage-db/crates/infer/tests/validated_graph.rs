//! Regression coverage for reusable graph validation, query budgets and proof replay.

mod support;

use sage_db_infer::{OptimizedExecutor, ValidatedGraph, Work, verify_rows};
use sage_db_reference::ReferenceExecutor;
use sage_db_types::{
    BaseGraph, Budget, Confidence, ControlStop, QueryControl, QueryError, RelationId, RuleProfile,
    RunToCompletion, SemanticLayer, SourceExecutor, SourceQuery, TermId,
};
use support::Builder;

fn diamond(profile: RuleProfile) -> (BaseGraph, Vec<TermId>) {
    let mut b = Builder::new(profile);
    let mut terms = b.terms_at(SemanticLayer::L1, 4);
    terms.push(b.term(SemanticLayer::L0));
    b.edge_c(terms[0], RelationId::DependsOn, terms[1]);
    b.edge_with_revision(
        terms[0],
        RelationId::DependsOn,
        terms[2],
        Confidence::Contested,
        3,
    );
    b.edge_c(terms[1], RelationId::DependsOn, terms[3]);
    b.edge_c(terms[2], RelationId::DependsOn, terms[3]);
    b.edge_c(terms[3], RelationId::IsA, terms[4]);
    b.edge_c(terms[4], RelationId::Contradicts, terms[0]);
    (b.build(), terms)
}

struct Stop;
impl QueryControl for Stop {
    fn checkpoint(&self) -> Result<(), ControlStop> {
        Err(ControlStop::Cancelled)
    }
}

#[test]
fn cold_and_warm_answers_match_the_reference_across_sources_and_profiles() {
    for profile in [RuleProfile::LegacyV1, RuleProfile::FormalV1] {
        let (graph, terms) = diamond(profile);
        let graph = ValidatedGraph::new(graph);
        let executor = OptimizedExecutor::new();
        for source in terms {
            for relation in RelationId::ALL {
                let query = SourceQuery {
                    snapshot: graph.graph().snapshot(),
                    source,
                    relation,
                    with_proof: true,
                    budget: Budget::DEFAULT,
                };
                let expected = ReferenceExecutor::new()
                    .solve(graph.graph(), &query, &RunToCompletion)
                    .unwrap();
                let mut work = Work::new(query.budget);
                let answer = executor
                    .solve_validated(&graph, &query, &RunToCompletion, &mut work)
                    .unwrap();
                assert_eq!(answer.canonical_rows(), expected.canonical_rows());
                assert!(answer.proofs_complete());
                assert_eq!(
                    verify_rows(graph.graph(), &answer).unwrap().len(),
                    answer.rows.len()
                );
            }
        }
    }
}

#[test]
fn cold_refusal_does_not_warm_validation_and_hot_queries_still_pay_for_work() {
    let (raw, terms) = diamond(RuleProfile::FormalV1);
    let graph = ValidatedGraph::new(raw);
    let executor = OptimizedExecutor::new();
    let query = SourceQuery {
        snapshot: graph.graph().snapshot(),
        source: terms[0],
        relation: RelationId::DependsOn,
        with_proof: false,
        budget: Budget::DEFAULT,
    };
    let tiny = SourceQuery {
        budget: Budget {
            max_steps: 1,
            ..Budget::DEFAULT
        },
        ..query
    };
    let solve = |q: &SourceQuery, control: &dyn QueryControl| {
        executor.solve_validated(&graph, q, control, &mut Work::new(q.budget))
    };

    assert!(matches!(
        solve(&tiny, &RunToCompletion),
        Err(QueryError::BudgetExceeded(_))
    ));
    let raw = executor
        .solve(graph.graph(), &query, &RunToCompletion)
        .unwrap();
    let cold = solve(&query, &RunToCompletion).unwrap();
    assert_eq!(
        cold.stats, raw.stats,
        "a partial validation may not certify the graph"
    );

    let next = SourceQuery {
        source: terms[2],
        ..query
    };
    let raw_next = executor
        .solve(graph.graph(), &next, &RunToCompletion)
        .unwrap();
    let warm = solve(&next, &RunToCompletion).unwrap();
    assert_eq!(raw_next.canonical_rows(), warm.canonical_rows());
    assert!(warm.stats.steps > 0 && warm.stats.steps < raw_next.stats.steps);
    assert!(matches!(
        solve(&tiny, &RunToCompletion),
        Err(QueryError::BudgetExceeded(_))
    ));
    assert!(matches!(
        solve(&next, &Stop),
        Err(QueryError::Stopped(ControlStop::Cancelled))
    ));
    let mut wrong = next;
    wrong.snapshot.version = sage_db_types::KbVersion::new(99);
    assert!(solve(&wrong, &RunToCompletion).is_err());

    let unknown = SourceQuery {
        source: TermId::new(999),
        ..next
    };
    assert!(
        matches!(solve(&unknown, &RunToCompletion), Err(QueryError::UnknownTerm(id)) if id == unknown.source)
    );

    let mut shared = Work::new(next.budget);
    shared.step(7).unwrap();
    let answer = executor
        .solve_validated(&graph, &next, &RunToCompletion, &mut shared)
        .unwrap();
    assert_eq!(answer.stats.steps, warm.stats.steps + 7);
}

#[test]
fn a_pass_under_legacy_rules_cannot_approve_an_equal_layer_definition_under_formal_rules() {
    let executor = OptimizedExecutor::new();
    for profile in [RuleProfile::LegacyV1, RuleProfile::FormalV1] {
        let mut b = Builder::new(profile);
        let source = b.term(SemanticLayer::L1);
        let target = b.term(SemanticLayer::L1);
        b.edge_c(source, RelationId::IsA, target);
        let view = ValidatedGraph::new(b.build());
        let query = SourceQuery {
            snapshot: view.graph().snapshot(),
            source,
            relation: RelationId::IsA,
            with_proof: false,
            budget: Budget::DEFAULT,
        };
        for _ in 0..2 {
            let result = executor.solve_validated(
                &view,
                &query,
                &RunToCompletion,
                &mut Work::new(query.budget),
            );
            match profile {
                RuleProfile::LegacyV1 => assert_eq!(result.unwrap().rows[0].to, target),
                RuleProfile::FormalV1 => {
                    assert!(matches!(result, Err(QueryError::InvalidRequest { .. })))
                }
            }
        }
    }
}

/// Validation on its own pays once, refuses an invalid graph, and is then free.
///
/// The projections can reach a request that evaluates no source at all, so the pass has
/// to be available without a query. It must charge its real work on the cold call, report
/// nothing on a warm one, and never record success for a graph the profile rejects.
#[test]
fn validation_alone_charges_once_and_costs_nothing_when_warm() {
    let (raw, _terms) = diamond(RuleProfile::FormalV1);
    let graph = ValidatedGraph::new(raw);

    let mut cold = Work::new(Budget::DEFAULT);
    graph.validate(&RunToCompletion, &mut cold).unwrap();
    assert!(cold.steps() > 0 && cold.work_bytes() > 0);

    let mut warm = Work::new(Budget::DEFAULT);
    graph.validate(&RunToCompletion, &mut warm).unwrap();
    assert_eq!(
        (
            warm.steps(),
            warm.work_rows(),
            warm.work_bytes(),
            warm.proof_nodes()
        ),
        (0, 0, 0, 0),
        "a retained pass must not be paid for twice"
    );

    // A cold invalid graph is refused and stays unchecked, so the next call checks again.
    let mut b = Builder::new(RuleProfile::LegacyV1);
    let outer = b.term(SemanticLayer::L1);
    let inner = b.term(SemanticLayer::L2);
    b.edge_c(outer, RelationId::IsA, inner);
    let invalid = ValidatedGraph::new(b.build());
    for _ in 0..2 {
        assert!(matches!(
            invalid.validate(&RunToCompletion, &mut Work::new(Budget::DEFAULT)),
            Err(QueryError::InvalidRequest { .. })
        ));
    }
    assert!(matches!(
        invalid.validate(&Stop, &mut Work::new(Budget::DEFAULT)),
        Err(QueryError::Stopped(ControlStop::Cancelled))
    ));
}
