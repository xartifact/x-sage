import {
  ConceptFrontmatterSchema, ConceptIdSchema, ConfidenceSchema, EdgeSchema, EdgeTypeSchema,
  GraphEdgeSchema, GraphNodeSchema, GraphSchema,
} from "@x-sage/core/types";
import type { ActivateOptions, Activation, EdgeHit, NativeTermReader } from "@x-sage/service";

export function unavailable(): Error {
  return new Error("x-sage-db term read unavailable");
}

export function record(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? value as Record<string, unknown>
    : undefined;
}

// A native projection must supply every confidence and every local endpoint.
// The Markdown input schemas also accept default confidences and cross-KB refs.
export const nativeSlug = ConceptIdSchema.max(64);
const nodeSchema = GraphNodeSchema.extend({ id: nativeSlug });
const authoredEdge = EdgeSchema.extend({ target: nativeSlug, confidence: ConfidenceSchema });
const graphEdge = GraphEdgeSchema.extend({
  ...authoredEdge.shape, from: nativeSlug, derived: nativeSlug.array().optional(),
});
const graphSchema = GraphSchema.extend({ nodes: nodeSchema.array(), edges: graphEdge.array() });
const slugs = nativeSlug.array();
const documentSchema = ConceptFrontmatterSchema.pick({ source: true }).extend({ edges: authoredEdge.array() });

function summary(value: unknown) {
  const row = record(value);
  return {
    node: nodeSchema.parse(row?.node),
    requires: slugs.parse(row?.requires),
    loadNext: slugs.parse(row?.loadNext),
  };
}

function checkEndpoints(edges: Activation["directEdges"], ids: Set<string>) {
  for (const edge of edges) {
    if (!ids.has(edge.from) || !ids.has(edge.target) || edge.derived?.some(id => !ids.has(id))) {
      throw unavailable();
    }
  }
}

export function publicationGraph(value: unknown) {
  const graph = graphSchema.parse(value);
  const ids = new Set(graph.nodes.map(node => node.id));
  if (ids.size !== graph.nodes.length) throw unavailable();
  checkEndpoints(graph.edges, ids);
  return graph;
}

type EdgeOptions = Parameters<NonNullable<NativeTermReader["readEdges"]>>[1];

export function publicationEdges(value: unknown, slug: string, options: EdgeOptions): EdgeHit[] {
  const result = record(value);
  if (result?.id !== slug || result.direction !== options.direction || !Array.isArray(result.edges)) {
    throw unavailable();
  }
  return result.edges.map((value: unknown) => {
    const hit = record(value);
    const direction = hit?.direction;
    if ((direction !== "both" && direction !== "in" && direction !== "out") ||
        (options.direction !== "both" && direction !== "both" && direction !== options.direction) ||
        (options.type !== undefined && hit?.type !== options.type) ||
        typeof hit?.derived !== "boolean" || (!options.derived && hit.derived)) throw unavailable();
    return {
      direction, type: EdgeTypeSchema.parse(hit.type), confidence: ConfidenceSchema.parse(hit.confidence),
      other: nodeSchema.parse(hit.other), derived: hit.derived,
    };
  });
}

/** Decode traversal facts in native order. The document describes all authored outgoing edges,
 * including edges to terms a strategy did not visit. */
export function publicationActivation(value: unknown, slug: string, options: ActivateOptions) {
  const row = record(value);
  const strategy = options.strategy ?? null;
  const depth = options.depth ?? (strategy === null ? 1 : 2);
  if (row?.concept !== slug || row.strategy !== strategy || row.depth !== depth ||
      (row.markdown !== undefined && row.markdown !== "") ||
      (row.molecule !== undefined && row.molecule !== "")) throw unavailable();
  const origin = summary(row);
  const visited = slugs.parse(row.visited);
  if (!Array.isArray(row.neighbors)) throw unavailable();
  const neighbors = row.neighbors.map(summary);
  const ids = new Set(visited);
  const members = new Set([slug, ...neighbors.map(({ node }) => node.id)]);
  if (origin.node.id !== slug || visited[0] !== slug || ids.size !== visited.length ||
      members.size !== neighbors.length + 1 || members.size !== ids.size ||
      visited.some(id => !members.has(id))) throw unavailable();
  const directEdges = graphEdge.array().parse(row.directEdges);
  checkEndpoints(directEdges, ids);

  const document = documentSchema.parse(row.document);
  const frontmatter = ConceptFrontmatterSchema.parse({ ...origin.node, ...document, triggers: row.triggers });
  const facts = {
    concept: slug, strategy, depth, ...origin, triggers: frontmatter.triggers, directEdges, neighbors, visited,
  };
  return { facts, frontmatter };
}
