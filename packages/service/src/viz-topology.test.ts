import { afterAll, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { kb } from "./kb.ts";
import { ifNoneMatchSatisfies, readFixtureTopology, topologyEtag, vizTopologyFromGraph } from "./viz-topology.ts";

/**
 * The topology validator's mechanics.
 *
 * The point of these cases is what a `304` is allowed to skip: a matching read
 * must decide without building a payload at all, so no concept file is parsed.
 */

const root = await mkdtemp(join(tmpdir(), "x-sage-topology-unit-"));
await mkdir(join(root, "concepts", "L0-axioms"), { recursive: true });
await writeFile(join(root, "concepts", "L0-axioms", "agent.md"), `---
id: agent
atom: "一个主体"
layer: 0
domain: [test]
confidence: confirmed
source: synthesis
triggers: [主体]
edges: []
---

# agent

正文。
`);
const ctx = kb(root);

test("a matching validator decides without building a payload", async () => {
  const first = await readFixtureTopology(ctx, "json", undefined);
  expect(first.notModified).toBe(false);
  if (first.notModified) throw new Error("unreachable");
  expect(first.payload.nodes[0]).toMatchObject({ id: "agent", source: "synthesis", triggers: ["主体"] });

  const repeated = await readFixtureTopology(ctx, "json", first.etag);
  expect(repeated.notModified).toBe(true);
  // No payload member at all: a `304` cannot have come from a rebuild.
  expect("payload" in repeated).toBe(false);
});

test("the fixture fingerprint is metadata only, and a representation owns its validator", async () => {
  const jsonRead = await readFixtureTopology(ctx, "json", undefined);
  const statsRead = await readFixtureTopology(ctx, "stats", undefined);
  expect(statsRead.etag).not.toBe(jsonRead.etag);
  const crossed = await readFixtureTopology(ctx, "stats", jsonRead.etag);
  expect(crossed.notModified).toBe(false);
});

test("If-None-Match is compared weakly, accepts `*`, and ignores stray elements", () => {
  const etag = topologyEtag("kb", "json", "basis");
  expect(etag).toStartWith('W/"');
  expect(ifNoneMatchSatisfies(undefined, etag)).toBe(false);
  expect(ifNoneMatchSatisfies(etag, etag)).toBe(true);
  expect(ifNoneMatchSatisfies(`"other", ${etag}`, etag)).toBe(true);
  expect(ifNoneMatchSatisfies("*", etag)).toBe(true);
  // A strong form of the same weak tag is the same validator under RFC 9110.
  expect(ifNoneMatchSatisfies(etag.slice(2), etag)).toBe(true);
  expect(ifNoneMatchSatisfies('W/"topo-deadbeef"', etag)).toBe(false);
});

test("a node without manifest metadata is refused rather than half-rendered", () => {
  const graph = {
    nodes: [{
      id: "agent", atom: "一个主体", layer: 0 as const, domain: ["test"],
      confidence: "confirmed" as const, filePath: "concepts/L0-axioms/agent.md",
    }],
    edges: [],
  };
  expect(() => vizTopologyFromGraph(graph, [])).toThrow("Incomplete visualizer metadata");
});

afterAll(async () => {
  await rm(root, { recursive: true, force: true });
});
