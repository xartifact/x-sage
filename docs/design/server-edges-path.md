# Edge and path compatibility reads

The loopback HTTP process serves `GET /api/concepts/:slug/edges` and `GET /api/path`.
Each requires an explicit read grant for the opened KB. An optional `kb` selector must name
that KB's committed slug. The CLI's JSON and text output shapes are served directly.

The edge endpoint accepts `dir=in|out|both`, a registered relation name in `type`, and
`derived=true`. Directed assertions retain their direction and declared confidence, with
parallel supports displayed separately. Symmetric relations are grouped as `both`, with
the strongest support as required by the native profile. When requested, derived-only
directed facts come from the canonical evaluator, including its strongest-path confidence.
Direct supports remain authored rows. The text renderer labels inferred-only rows.

The path endpoint accepts `from` and `to` slugs. The native shortest-path query decides
reachability and distance using authored assertions in either traversal direction.
The compatibility view selects among equal-length paths by legacy declaration order, and
checks that it has the canonical length. Identical known endpoints produce a one-node path.
Disconnected known endpoints return a complete empty result. Unknown and retired endpoints
return 404, including when both slugs are the same.

Both responses are built over one authorized durable snapshot. The same request ledger
bounds projection, ordering and rendering. Calls to the fact evaluator share a cumulative
evaluation allowance. Work exhaustion, stop and incomplete import refuse the response.
These routes do not mutate the Store or read original Markdown files.

## Reusing a committed graph

The Rust service retains one immutable structural graph for the durable publication. Its
identity includes the KB, version, CURRENT manifest hash, graph digest and rule binding.
Each read still authorizes the caller, checks the expected publication and import state, and
borrows the records it projects from the current Store. A new publication needs a fresh
graph, including when a proposal advances the version without changing any active edge.

The first native derived fact query on a graph pays for whole-graph semantic validation.
A successful pass is recorded on the object that owns that graph. Later sources and
relations can reuse the pass. A failed or interrupted validation leaves it unchecked.
The evaluator still verifies the query binding, charges evaluation, observes cancellation
and produces its own rows and proofs on every call. The graph owns the reservation for its
indices across requests. Each request owns the reservation for its borrowed record tables.

These paths differ in where the answer is computed. At `4f6da2b`, the commit the US-584
table below measured, the public edges route called the private Rust
`ReadGraphSnapshot` RPC and computed its legacy semantic graph in TypeScript over the
whole graph. That RPC reuses the structural graph, and a structural read does not
initiate semantic validation.

The current public projections read the native publication form of the same routes
instead — `/api/graph?semantic=true`, `/api/concepts/:slug/edges` and
`/api/concepts/:slug`, each with `publication=true`. Those forms are answered by the
canonical evaluator on the retained graph, so the semantic graph, the typed incoming
edges and the activation prerequisites are all native rows. They share one graph cache
with the native compatibility routes: one whole-graph validation per publication rather
than per source, one evaluation per source that can contribute a row, and no evaluation
for a source whose authored premises cannot compose. `ReadGraphSnapshot` remains the
structural read, not a semantic one.

## Local performance measurements (US-584)

The baseline was commit `616bf377`; the optimized column is `4f6da2b`, where the public
edges route still computed its closure in TypeScript, so those rows measure that path and
not the native publication projections described above. Measurements used Rust 1.98.1
release builds, Bun 1.4.5 and an Apple M4 Pro on macOS arm64. Times below are
milliseconds.

| Read | Baseline P50 | Optimized P50 | Baseline P95 | Optimized P95 |
| --- | ---: | ---: | ---: | ---: |
| Inference, 10,000 terms, one reachable target | 2.010 | 0.190 | 2.092 | 0.199 |
| Native HTTP, outgoing derived edges | 0.604 | 0.559 | 0.639 | 0.598 |
| Native HTTP, incoming derived edges | 1.647 | 0.748 | 1.743 | 0.795 |
| Public Bun HTTP, outgoing derived edges | 1.240 | 1.207 | 1.834 | 1.773 |
| Public Bun HTTP, incoming derived edges | 1.245 | 1.207 | 1.781 | 1.725 |

The inference fixture has 9,967 authored assertions and rotates 32 source terms. Each
release binary ran five times, with alternating launch order, 120 initial evaluations
and 500 measured evaluations per process. The table gives the median of the five
per-process percentiles. Median first evaluation was 2.288 ms before and 2.325 ms
after. Warm work fell from 189,610 to 39,874 charged steps and from 5,483,779 to
4,073,911 charged bytes per query. These are executor counters.

HTTP used 96 terms in 32 three-term chains with 64 assertions. Each variant ran eight
fresh Rust server processes in alternating baseline/candidate batches, with 384 serial
timed reads per route and direction. The test used real loopback HTTP, Bun dispatch,
Rust handlers, canonical transactions and the Store's model filesystem. All 128 response
body fingerprints matched the baseline. Both endpoints exposed the new derived targets
and confidence after a relation proposal was approved.

Across 48 proposal commits, P50 went from 0.448 to 0.465 ms and P95 from 0.679 to
0.626 ms. Each route had 24 first outgoing reads after a commit. For native reads,
P50/P95 went from 0.619/0.665 to 0.632/0.672 ms. For public reads they went from
1.312/1.648 to 1.296/1.955 ms. Median resident size of the Rust process after the
warm reads went from 6,240 to 6,432 KiB. Production storage latency, concurrency and
larger public API workloads require separate measurements.

Incoming native reads currently evaluate the relation from multiple candidate sources
within a request. They benefit most from sharing the validation pass. On the public
route the observed median improvement on this fixture was about 3%; Bun still receives
the full graph and computes closure. Profiling that transfer and TypeScript closure is
the next measurement for a public API latency target.
