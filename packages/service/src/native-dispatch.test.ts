import { expect, test } from "bun:test";

import { handleRequest, type NativeTermReader } from "./api.ts";
import { kb } from "./kb.ts";
import type { Activation } from "./query.ts";
import type { EdgeHit } from "./graph.ts";
import type { Graph, GraphNode } from "@x-sage/core";

/**
 * Native dispatch chooses the database's facts, not a Bun re-derivation.
 *
 * The three routes below used to compute the answer here from the authored
 * snapshot. That is a different algebra: a `formal-v1` database derives R3
 * dependencies (definition assertions imply `depends-on`) and reports widest
 * support, neither of which the Markdown closure produces. These cases pin that
 * the ports are called as the public route describes them, that no snapshot is
 * read on their behalf, and that a missing port fails closed.
 */

const ctx = kb("/nonexistent-native-dispatch-kb");

const node: GraphNode = {
  id: "agent",
  atom: "一个主体",
  layer: 0,
  domain: ["test"],
  confidence: "confirmed",
  filePath: "concepts/L0-axioms/agent.md",
};
const neighbor: GraphNode = { ...node, id: "goal", atom: "一个目标" };
const semantic: Graph = {
  nodes: [node, neighbor],
  edges: [{ from: "agent", type: "depends-on", target: "goal", confidence: "confirmed", derived: ["value"] }],
};

function reader(overrides: Partial<NativeTermReader>): NativeTermReader {
  return {
    kbSlug: "default",
    async readTermText() { return null; },
    async readTermDocument() { return null; },
    ...overrides,
  } as NativeTermReader;
}

test("semantic graph reads the database port once and never the snapshot", async () => {
  const calls: string[] = [];
  const native = reader({
    async readSemanticGraph() {
      calls.push("semantic");
      return semantic;
    },
    async readGraphSnapshot() {
      calls.push("snapshot");
      return { graph: { nodes: [], edges: [] }, manifest: [] };
    },
  });
  const response = await handleRequest(ctx, { method: "GET", path: "/graph", query: { semantic: "true" } }, undefined, native);
  expect(response.status).toBe(200);
  expect(JSON.parse(response.body)).toEqual(semantic);
  expect(calls).toEqual(["semantic"]);
});

test("the authored graph still comes from the snapshot without the semantic flag", async () => {
  const calls: string[] = [];
  const native = reader({
    async readSemanticGraph() {
      calls.push("semantic");
      return semantic;
    },
    async readGraphSnapshot() {
      calls.push("snapshot");
      return { graph: { nodes: [node], edges: [] }, manifest: [] };
    },
  });
  const response = await handleRequest(ctx, { method: "GET", path: "/graph", query: {} }, undefined, native);
  expect(JSON.parse(response.body)).toEqual({ nodes: [node], edges: [] });
  expect(calls).toEqual(["snapshot"]);
});

test("a semantic read without the canonical port fails closed instead of recomputing", async () => {
  const calls: string[] = [];
  const native = reader({
    async readGraphSnapshot() {
      calls.push("snapshot");
      return { graph: semantic, manifest: [] };
    },
  });
  const response = await handleRequest(ctx, { method: "GET", path: "/graph", query: { semantic: "true" } }, undefined, native);
  expect(response.status).toBe(503);
  expect(JSON.parse(response.body)).toEqual({ error: "Operation is not connected to x-sage-db" });
  expect(calls).toEqual([]);
});

test("edge reads pass the parsed options and never read a snapshot", async () => {
  const seen: unknown[] = [];
  const hits: EdgeHit[] = [
    { direction: "in", type: "depends-on", confidence: "confirmed", other: neighbor, derived: true },
  ];
  const native = reader({
    async readEdges(slug, options) {
      seen.push([slug, options]);
      return hits;
    },
    async readGraphSnapshot() {
      throw new Error("edge reads must not load the whole graph");
    },
  });
  const response = await handleRequest(
    ctx,
    { method: "GET", path: "/concepts/agent/edges", query: { dir: "in", type: "depends-on", derived: "true" } },
    undefined,
    native,
  );
  expect(response.status).toBe(200);
  expect(JSON.parse(response.body)).toEqual({ id: "agent", direction: "in", edges: hits });
  expect(seen).toEqual([["agent", { direction: "in", type: "depends-on", derived: true }]]);
});

test("edge direction defaults to both and text keeps the server-rendered bytes", async () => {
  const seen: unknown[] = [];
  const native = reader({
    async readEdges(slug, options) {
      seen.push([slug, options]);
      return [{ direction: "both", type: "contradicts", confidence: "contested", other: neighbor, derived: false }];
    },
  });
  const response = await handleRequest(
    ctx,
    { method: "GET", path: "/concepts/agent/edges", query: { format: "text" } },
    undefined,
    native,
  );
  expect(seen).toEqual([["agent", { direction: "both", derived: false }]]);
  expect(response.body).toBe("↔ contradicts (1):\n  goal  L0  contested    一个目标\n");
});

test("a missing concept is a 404 and an empty answer stays empty", async () => {
  const missing = reader({ async readEdges() { return null; } });
  const notFound = await handleRequest(ctx, { method: "GET", path: "/concepts/absent/edges", query: {} }, undefined, missing);
  expect(notFound.status).toBe(404);
  expect(JSON.parse(notFound.body)).toEqual({ error: "Concept not found: absent" });

  const empty = reader({ async readEdges() { return []; } });
  const response = await handleRequest(ctx, { method: "GET", path: "/concepts/agent/edges", query: {} }, undefined, empty);
  expect(response.status).toBe(200);
  expect(JSON.parse(response.body)).toEqual({ id: "agent", direction: "both", edges: [] });
});

test("public edge validation still runs before the database is asked", async () => {
  const calls: string[] = [];
  const native = reader({ async readEdges() { calls.push("edges"); return []; } });
  for (const query of [{ dir: "sideways" }, { type: "bogus" }]) {
    const response = await handleRequest(ctx, { method: "GET", path: "/concepts/agent/edges", query }, undefined, native);
    expect(response.status).toBe(400);
  }
  expect(calls).toEqual([]);
});

function activation(options: { strategy: "exploration" | "validation" | "generation" | null; depth: number }): Activation {
  return {
    concept: "agent",
    strategy: options.strategy,
    depth: options.depth,
    raw: "---\nid: agent\n---\n\n# Text\n",
    molecule: "# Text",
    triggers: ["agent"],
    node,
    directEdges: [{ from: "agent", type: "depends-on", target: "value", confidence: "confirmed" }],
    requires: ["value", "goal"],
    loadNext: [],
    neighbors: [],
    visited: ["agent"],
  };
}

test("activation runs the database traversal with the requested strategy and depth", async () => {
  const seen: unknown[] = [];
  const native = reader({
    async readCanonicalActivation(slug, options) {
      seen.push([slug, options]);
      return activation({ strategy: options.strategy ?? null, depth: options.depth ?? 1 });
    },
  });
  const response = await handleRequest(
    ctx,
    { method: "GET", path: "/concepts/agent", query: { strategy: "validation", depth: "3" } },
    undefined,
    native,
  );
  expect(response.status).toBe(200);
  const body = JSON.parse(response.body) as { requires: string[]; markdown: string };
  expect(body.requires).toEqual(["value", "goal"]);
  expect(body.markdown).toBe("---\nid: agent\n---\n\n# Text\n");
  expect(seen).toEqual([["agent", { strategy: "validation", depth: 3 }]]);
});

test("activation defaults depth in the adapter, not the route", async () => {
  const seen: unknown[] = [];
  const native = reader({
    async readCanonicalActivation(slug, options) {
      seen.push([slug, options]);
      return activation({ strategy: null, depth: 1 });
    },
  });
  await handleRequest(ctx, { method: "GET", path: "/concepts/agent", query: {} }, undefined, native);
  expect(seen).toEqual([["agent", {}]]);
});

test("activation text and markdown keep the server rendering", async () => {
  const native = reader({ async readCanonicalActivation() { return activation({ strategy: null, depth: 1 }); } });
  const text = await handleRequest(ctx, { method: "GET", path: "/concepts/agent", query: { format: "text" } }, undefined, native);
  expect(text.body).toContain("[CONCEPT: agent]\nATOM: 一个主体\n");
  expect(text.body).toContain("REQUIRES: [value, goal]");
  expect(text.body).toContain("# Text");

  const markdown = await handleRequest(ctx, { method: "GET", path: "/concepts/agent", query: { format: "markdown" } }, undefined, native);
  expect(markdown.body).toBe("---\nid: agent\n---\n\n# Text\n\n");
});

test("a missing concept is a 404 and a missing canonical port fails closed", async () => {
  const missing = reader({ async readCanonicalActivation() { return null; } });
  const notFound = await handleRequest(ctx, { method: "GET", path: "/concepts/absent", query: {} }, undefined, missing);
  expect(notFound.status).toBe(404);
  expect(JSON.parse(notFound.body)).toEqual({ error: "Concept not found: absent" });

  const legacy = reader({
    async readGraphSnapshot() {
      return { graph: semantic, manifest: [] };
    },
  });
  const response = await handleRequest(ctx, { method: "GET", path: "/concepts/agent", query: {} }, undefined, legacy);
  expect(response.status).toBe(503);
  expect(JSON.parse(response.body)).toEqual({ error: "Operation is not connected to x-sage-db" });
});

test("activation strategy and depth validation still precede the database call", async () => {
  const calls: string[] = [];
  const native = reader({ async readCanonicalActivation() { calls.push("activation"); return null; } });
  for (const query of [{ strategy: "bogus" }, { depth: "0" }]) {
    const response = await handleRequest(ctx, { method: "GET", path: "/concepts/agent", query }, undefined, native);
    expect(response.status).toBe(400);
  }
  expect(calls).toEqual([]);
});
