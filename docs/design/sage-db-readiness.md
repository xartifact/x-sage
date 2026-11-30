# sage-db real-KB readiness

Updated: 2026-11-28. History: the 2026-11-20 assessment below said "not ready"; the
real-KB switch has since been performed. This file now leads with the activated state
and keeps every earlier bounded capture as immutable history.

## Decision

**Activated on 2026-11-27; still short of a finished product.** The Bun public
entry serves REST and the knowledge base authority is the Rust `sage-db` service on
the same host. `sage-db/README.md` carries the verified activation record and the
limitations that survive activation.

What activation does **not** claim:

- **Format is not frozen.** `format major 0`; `crates/format/src/lib.rs` says nothing
  here is a compatibility promise. An upgrade may require an offline migration.
- **Incomplete lifecycles.** Term retirement has no kernel command (the
  `TermRetired` event is registered in the format layer only). V7 lifecycle and
  reference obligations stay with kernel.
- **No power-loss or media-durability proof.** Durable ACK, the named x99
  kernel/Btrfs backend and the process-kill harness are separate scopes.
- **Single node.** No multi-process writers, cross-KB transactions, HA or replicas.
- **Search and cache are not in sage-db.** `crates/query` has no BM25 or cache;
  REST `search` matches the manifest projection inside the Bun service.

Readiness is therefore per boundary, not one flag. `system.md` §5 owns the phase
exit conditions; `kernel-operations.md` owns which record lifecycles actually exist.

## Prior assessment (superseded, kept for traceability)

The 2026-11-20 text read: *"Not ready for activation. Continue kernel, query, service
and migration implementation."* P1 acceptance then covered a bounded software/storage
scope, not the business kernel, service or migration tooling. That assessment was
correct for its date; it is not a description of the current deployment.

The local registry still names only `kb/default`. A local checkout without
`knowledge.db` selects Markdown authority (`packages/service/src/authority.ts`),
which remains the correct behaviour for development fixtures — it says nothing about
the deployment, whose authority is reported by `GET /api/health`.

## Actual deployment source（2026-11-19 观察，已由激活取代）

This section records what the target looked like *before* migration; keep it for the
capture identities, do not read it as the current deployment.

The x99 target is Linux7.2.11-arch1-1 x86_64 on Btrfs. At observation it served a
Markdown-authority KB at `/opt/xartifact/x-sage/data/kb/default` through the legacy
container: 41 concepts / 173 authored edges, 15 proposal files, 5 checkpoints. The
local 22-concept/94-edge checkout was then a stale subset with 19 concepts only on the
server, so it must never be used as the complete migration input.

The read-only preparation capture held all 73 source files / 335915 bytes, with remote
pre/post inventories and every transferred byte matching. Session evidence and source
hashes are recorded in `/private/tmp/sage-db-real-cutover-20261119`
(inventory6f2d7436, capture1b645c8d). A checked `OsFileSystem::for_root` policy binds
the named x99 kernel/Btrfs context; it does not create a generic Linux allowlist. The
qualification harness exercises real Store operations and process recovery on that
device; **device power-loss remains outside the measured evidence**.

Every preparation step listed there — source archive, self-contained native preparation,
staged import rehearsal on the private model and x99 Btrfs, runtime service,
backup/restore tooling, write-freeze and activation — is now complete. What is still
absent is a formal phase acceptance and a compatibility promise for the format.

## Boundary status

The earlier version of this table listed "exit before activation" gates. Activation
happened; the same boundaries are now stated as what exists and what is still missing.

| Boundary | Live now | Still missing |
|---|---|---|
| P1 persistence | Accepted bounded software scope; format draft major 0; production `CURRENT` at v391 | Preserve semantics and real-byte recovery regressions |
| OS backend | Checked `for_root` for linux/x86_64 kernel7.2.11-arch1-* on actual Btrfs | No generic Linux allowlist; no power-loss claim |
| P2 kernel | KB authorization, budgeted traversal, Term creation, existing-Term atom/body, Claim and RelationAssert proposals with committed-profile graph validation, session/Frontier lifecycle, CAS/retry and atomic decisions | **Term retirement** and the remaining typed lifecycles; V7 lifecycle/reference obligations; complete read/write sets |
| P3 query | Four-family SnapshotView, verified Rules/graph identity, complete fact queries, unfiltered Requires ordering, authored shortest navigation, authorized borrowed catalog | Search, cache, `min_conf`, historical access — none are in `query` today |
| P4 service | Credential verifier, generated protocol, 10 RPCs, loopback HTTP/1.1 runtime, canonical response assembly — **running in production** | Broader REST surface parity (search/cache stay on the Bun side) |
| P5 migration | Archive, self-contained native preparation, guarded staged executor, offline backup/restore, **completed production activation** | Formal phase acceptance; a scoped migration path for a future format change |
| Format promise | Major 0 | Satisfy storage §4.4 including scoped migration tools before claiming major 1 |

`Store::record` is a borrowed typed read, gated on the SAME durable
publication and coverage as outcome lookup, with actual caller-ledger checkpoints
and entry charges for searched rows. It does not decode a second wire format or
expose a separate publication slot.

`kernel::review::assess_approval` reads the actual stored pending Proposal and its
baseline on one immutable Store borrow. Its required existing-object dependencies
must still be derived by the future payload planner. It returns an assessment,
not a committed decision. The separate `claims` command family now implements
Claim text-edit proposal submission and review. It derives dependencies from the
actual stored payload, rejects unsupported pinned expected versions, and writes
Claim/Proposal/outcome atomically. Rejection or a stale baseline is a committed
Proposal decision with wire result_kind 0; it does not extend the outcome enum.
Exact retries return the original version/payload before stale-state checks.
Auxiliary session checkpoints have explicit WriteAux create/revise and separately
Read-authorized full-content access; their CAS and real Store outcome cover
restart/retry. Existing-Term atom/body proposals and Frontier auxiliary lifecycles are
implemented; **other record/graph lifecycles, notably Term retirement, remain absent**.
Per-KB credentials are loaded through token files at startup, and the HTTP/1.1 JSON
runtime is live in production (see `sage-db/README.md`).
Ordinary commands do not scan other Pending proposals.

The canonical typed-event bridge delegates to the existing family codecs and
retains exact encoded field bytes. Committed blob reads verify actual returned
bytes and carry a real retained reservation beyond attempt-facade drop. Known
committed damage invalidates normal serving; ceilings, real budget/control,
filesystem transport and internal defects remain separate.

See [kernel-operations](kernel-operations.md) for the explicit bounded operation
registry. This bounded list is P2 progress, not full P2 acceptance.

## Activation rules

Follow [migration.md](migration.md): prepare → validate → import-to-new-root →
verify → activate. Preserve all record families, audit, advisory bytes and blobs;
Markdown projection is not a substitute for an authoritative structured export.
The destination stays unrouted until import completion and all reconciliation
checks pass. Freeze writes and recheck source identity before changing routing.
No dual write or silent fallback to Markdown/SQLite is permitted.

The activation window described above has closed: new writes have already happened
(`CURRENT` advances per commit). Restarting an older source snapshot now loses
transactions and is **not** rollback. Recovery is the verified sage-db path —
`sage-db-admin backup`/`restore` plus the committed `CURRENT` chain, not the legacy
Markdown tree.

## Evidence limits

Current checks cover isolated implementation and represented fixtures. Model
crash worlds, process kills and OS advisory-lock checks have separate scopes;
none establishes platform power-loss behavior, RSS or all-input allocation bounds.
P1 captures remain immutable; this index and later P2 work have new identities.

The staged-import guard is persisted: an unfinished ImportSession prevents new ordinary
claim/session commands and session reads after restart. An exact prior committed request
still returns its original result. The guard is not itself an administrative importer or
authentication implementation. P2/P3/P4/P5 are not declared complete by these components.

## Historical captures (immutable, superseded by activation)

Everything from here down is a dated capture record: source identities, CI counts and the
conclusions drawn at that moment — including "Markdown41 remains authority" and "no
activation occurred". They are correct **for their dates only**. The deployment has since
been activated; see the Decision and Boundary status above for what is true now.

## Prior bounded capture

`final-bounded-snapshot-auth-20261119T182743Z` has572 source payloads (manifest e930a9f0)
and158 evidence artifacts (34bf5eb3). Local CI1303Rust/0,473Bun/0 and52contract/0
(overlapping), strict docs/toolsTS0; identical source on x99 passed workspace Rust,
6 policy and5 real-file Store/process cases, lint/fmt/docs, source checks before/after.
This is component integration, not activation readiness. Three navigation docs changed
after the capture; runtime source remains bound to it. Source reviews are not runtime
counts and all counts are bounded to their actual targets. No production data or route
was changed. Delegation is restricted to omp/pi; agy is no longer used.

## Prior bounded adoption (2026-11-20)

Capture final-bounded-text-frontier-20261119T191342Z binds581 source payloads
(MANIFEST b6fe81bd, EVIDENCE ec203ed9/141, CAPTURE955e62b9). Source integration15paths
=6existing+9new,566 outside unchanged. Exact local CI Rust1394/0 across95 summaries,
Bun473/0, separate contract52/0 overlaps main Bun, docs/toolsTS0. The same581 on x99
passed Rust1394/0, qualification6/0 and real-file5/0 with581 before/after and lint/docs0.
Concept text/Frontier commands and owner-backed current Term/body/all-current scans
are bounded additions, not full P2/query/service/native import readiness. Input plan
still has138 explicit target requirements. No production route or data write occurred.
Zero source drift is an AT-CAPTURE observation; this navigation edit follows it.

## Prior bounded adoption: 602 source payloads (2026-11-20)

Capture `final-bounded-protocol-query-command-20261119T202537Z` binds MANIFEST181ae950/602,
EVIDENCE16c23fb9/143 and CAPTURE9f4ab131. Local CI Rust1486/0 over103 summaries,
Bun475/0 and contract54/0 (overlapping), strict docs/toolsTS0. Fresh x99 verified602
before/after and passed Rust1486/0, policy6/0, actual-file/process5/0, lint/fmt/docs0.
Protocol/query/command integration is bounded source adoption. No listener, response assembly,
complete native import/verification, phase acceptance or cutover is claimed. The separately
authored mapping and response candidates remain held until their own findings close. Three
navigation files changed after the immutable capture; the remaining599 payloads stay exact.
Real x99 Markdown41 remains authority, with no production data, service or route writes.

## Prior bounded adoption: native preparation and response assembly (2026-11-20)

Root adopted16 paths (7 existing +9 new;595 outside existing inputs unchanged)
from `final-bounded-native-prepare-response-20261119T213824Z`: MANIFEST7916a989/611,
EVIDENCEa9f51307/177, CAPTURE8d4678b1. Local exact CI passed Rust1554/0 over108
summaries (12 explicitly ignored), Bun476/0 and contract55/0 (overlaps Bun), strict
docs/toolsTS0. The same611 source verified before/after on x99 and passed Rust1554/0,
policy6/0, real-file/process5/0 and clippy/fmt/strictdocs0.

Adopted: additive profile-aware Genesis/bootstrap (the old entry remains FormalV1);
canonical response assembly preserving recorded versions, original decision status,
Unknown request identity and real failure classes; self-contained native import
preparation with all73 source files in its required-reference package. Preparation
constructs262 family rows /264 whole-state rows and13 historical proposal restatements.
The real73-file dry-prepare probe passed separately from37 self-contained fixture tests
plus1 explicitly ignored operator probe. This is preparation, not committed import.

Native staged execution remains held for verification and resource findings. No
listener, REST compatibility, full query service, phase acceptance or cutover follows.
Real x99 Markdown41 is still authoritative. No production KB/service/config write,
stage/commit/push/deploy occurred; Git index and36 local KB files remain unchanged.
This navigation edit changes only three documentation payloads after capture.

## Prior bounded adoption: native execution, catalog and Requires (2026-11-20)

Root adopted22 paths (11 existing +11 new;600 outside existing payloads unchanged)
from `final-bounded-native-executor-catalog-requires-20261119T230820Z`:
MANIFEST1007aaea/622, EVIDENCEa2ca0d5b/321, CAPTURE91933ee4. Exact local CI passed
Rust1623/0 over112 summaries (12 explicitly ignored), Bun476/0 and contract55/0
(overlaps Bun), strict docs/toolsTS0. The same622 source verified before/after on x99
and passed Rust1623/0, policy6/0, actual-file/process5/0, clippy/fmt/strictdocs0.
All73 files in the five OS test artifact directories matched remote and local hashes.

Adopted: guarded staged native execution with complete current/history value checks,
blob and watermark verification; Read-authorized borrowed catalog with import isolation
and exact slug resolution; one-meter query continuation and complete unfiltered Requires
with dependency ordering, full answer/proofs and total work statistics. These components
have independent scoped source reviews; no phase is declared complete.

A separate591-source private rehearsal used byte-identical RootR7 executor production:
real73-file input,264 whole rows,90 blobs,5 watermarks, two reopens, verification then
completion. Model and actual x99 Btrfs invocations each passed one operator test; the
completed Snapshot has41 terms/173 assertions under LegacyV1. The final receipts bind
actual bytes; earlier construction receipts are explicitly superseded outside frozen
reports. This is not a final production source write-freeze or activation.

Navigation and fallible JSON ingress remain separate held candidates. No Rust listener,
complete REST compatibility, backup/restore protocol, production KB/service/config write,
stage/commit/push/deploy or cutover occurred. Git index and36 local KB files were unchanged.
This navigation edit changes only three documentation payloads after the immutable capture.


## Latest bounded adoption: relation proposals (2026-11-20)

The current capture is `final-bounded-relation-proposals-20261120T014228Z`:
MANIFEST99ec71a9/628, EVIDENCEf3e63cac/802, CAPTURE89b314aa. Root adopted9 paths
(6 existing +3 new), preserving619 outside existing payloads. Local and exact-source
x99 runs each passed Rust1675/0 over114 summaries, with12 ignored. Local Bun476/0
and contract55/0 overlap; strict docs/toolsTS0. x99 policy6/0, actual-file/process5/0,
lint/fmt/docs0 and73 artifact hash comparisons passed. The initial log pull255 remains
recorded; verified recovery copied the unchanged12 logs without rerunning tests.

RelationAssert op10/11 now submit and review authored edges through persisted intent,
endpoint baselines and the committed profile's canonical graph validator. Valid approval
writes Assertion, Proposal, allocation and outcome atomically. Declared attribution is
separate from reviewer identity and accepts empty text through the canonical800-byte
ceiling. Kernel's types/store/infer dependencies and their exact CI contract agree.
The prior executor/catalog/Requires/Navigation components remain byte-identical.

This does not finish P2: Term creation/retirement and other lifecycles remain open.
V7 lifecycle is normative and belongs to the kernel; infer's V1–V6 graph results do not
replace it. Descriptor ingress and offline backup/restore remain isolated candidates,
and no Rust HTTP/RPC runtime is adopted. The read-only x99 recheck at
2026-11-20T01:37:46Z still found73 files/335915 bytes, no drift and no knowledge.db.
No final write-stop freeze, production write, phase acceptance or cutover occurred.
Only three navigation documents change after this immutable capture.

## Prior bounded adoption: authored navigation (2026-11-20)

Root adopted4 paths (1 existing +3 new;621 outside existing payloads unchanged)
from `final-bounded-authored-navigation-20261119T234756Z`: MANIFESTf1200d5e/625,
EVIDENCEbbf25419/959, CAPTURE1bee02ed. Exact local CI passed Rust1640/0 over113
summaries (12 explicitly ignored), Bun476/0, contract55/0 (overlaps Bun), strict
docs/toolsTS0. The same625 source verified before/after on x99 and passed Rust1640/0,
policy6/0, actual-file/process5/0 and clippy/fmt/strictdocs0. All73 OS artifact files
matched remote and local hashes.

Adopted navigation returns the shortest undirected path over active authored assertions,
with original assertion identity/revision/direction and deterministic canonical ties. It is
not a semantic Fact or an inferred relationship. One canonical meter accounts actual
work rows, slot bytes, comparisons and attended reconstruction; budget/stop/allocation/
extent/invariant errors remain distinct. Requires exports and its scoped behavior remain
unchanged through the merge. No JSON ingress or relation-assert candidate is adopted.

A separate622-source private x99 Btrfs operator rehearsal imported the real73-file capture,
reopened, verified all264 whole rows/90 blobs/5 marks, completed, then reopened again.
All287 term/relation queries agreed with the independent reference executor;356 fact rows
had replayable proofs. All41 Requires queries matched reference rows and dependency order
(259 ordered terms in aggregate). This is an operator probe, not old Bun byte parity,
RSS/allocator evidence, full private-overlay CI, power-loss or service availability.

A read-only source recheck at2026-11-19T23:45:52Z still found73 files/335915 bytes and zero
changes versus the preparation capture; the old service remains Markdown41. This is not
the final write-stop freeze. No production KB/service/config write, stage/commit/push/deploy,
phase acceptance or cutover occurred. Index and36 local KB files were unchanged. This
navigation edit changes only three documentation payloads after the immutable capture.
