import { expect, test } from "bun:test";
import type { GraphEdge, GraphNode } from "@x-sage/core/types";
import type { EdgeHit } from "@x-sage/service";
import { publicationEdges, publicationGraph } from "./native-publication.ts";

const node: GraphNode = {
  id: "goal", atom: "A goal", layer: 1, domain: ["test"], confidence: "confirmed",
  filePath: "concepts/L1-core/goal.md",
};
const neighbor = { ...node, id: "need", filePath: "concepts/L1-core/need.md" };

test("semantic graph witnesses refer to local nodes and require an explicit confidence", () => {
  const edge: GraphEdge = { from: "goal", type: "depends-on", target: "need", confidence: "hypothetical", derived: [] };
  const graph = { nodes: [node, neighbor], edges: [edge] };
  expect(publicationGraph(graph)).toEqual(graph);
  for (const malformed of [
    { ...edge, derived: ["absent"] }, { ...edge, target: "other::need" }, { ...edge, confidence: undefined },
  ]) {
    expect(() => publicationGraph({ ...graph, edges: [malformed] })).toThrow();
  }
});

test("edge projection retains native direction and rejects hits outside the requested filters", () => {
  const options = { direction: "out", type: "contradicts", derived: false } as const;
  const hit: EdgeHit = { direction: "both", type: "contradicts", confidence: "contested", derived: false, other: neighbor };
  const reply = { id: "goal", direction: "out", edges: [hit] };
  expect(publicationEdges(reply, "goal", options)).toEqual([hit]);
  expect(() => publicationEdges({ ...reply, id: "other" }, "goal", options)).toThrow();
  expect(() => publicationEdges({ ...reply, direction: "in" }, "goal", options)).toThrow();
  for (const fields of [{ direction: "in" }, { direction: "invalid" }, { type: "enables" }, { derived: true }]) {
    const malformed = { ...reply, edges: [{ ...hit, ...fields }] };
    expect(() => publicationEdges(malformed, "goal", options)).toThrow();
  }
});
