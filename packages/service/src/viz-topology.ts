import { createHash } from "node:crypto";
import { readdir, stat } from "node:fs/promises";
import type { Dirent } from "node:fs";
import { basename, join } from "node:path";
import type { Graph, GraphNode, ManifestRow, Source } from "@x-sage/core";
import { ApiError } from "./http.ts";
import type { KbContext } from "./kb.ts";
import { buildVizPayload, vizFacts, type VizEdge, type VizPayload } from "./viz.ts";

/**
 * The visualiser's graph without any concept prose.
 *
 * `/api/viz?view=topology` answers from metadata only: the same nodes, edges and
 * counts as `/api/viz`, minus `molecule`. Two things follow from that, and both
 * are the point of the mode: the payload does not grow with the corpus body
 * bytes, and a conditional read can be settled without loading a single term
 * body.
 */
export interface VizTopologyNode extends GraphNode {
  tags?: string[];
  source: Source;
  triggers: string[];
}

export interface VizTopologyPayload {
  nodes: VizTopologyNode[];
  edges: VizEdge[];
  meta: VizPayload["meta"];
}

/** The publication a native read was served from; `version`/digest are decimal/hex strings. */
export interface PublicationBasis {
  readonly kbUuid: string;
  readonly version: string;
  readonly manifestSha256: string;
}

/** Topology from graph metadata plus manifest rows, with no body lookup. */
export function vizTopologyFromGraph(graph: Graph, rows: readonly ManifestRow[], tags = false): VizTopologyPayload {
  const metadata = new Map(rows.map((row) => [row.id, row]));
  const nodes = graph.nodes.map((node) => {
    const term = metadata.get(node.id);
    if (term === undefined) throw new Error("Incomplete visualizer metadata");
    return {
      id: node.id,
      atom: node.atom,
      layer: node.layer,
      domain: node.domain,
      ...(tags ? { tags: node.domain } : {}),
      ...(!tags || node.scope === undefined ? {} : { scope: node.scope }),
      confidence: node.confidence,
      source: term.source,
      triggers: term.triggers,
      filePath: node.filePath,
    };
  });
  return { nodes, ...vizFacts(graph.nodes, graph.edges) };
}

/** Topology from an already-built visualiser payload, dropping the prose. */
export function vizTopologyFromViz(payload: VizPayload, tags = false): VizTopologyPayload {
  return {
    nodes: payload.nodes.map((node) => ({
      id: node.id,
      atom: node.atom,
      layer: node.layer,
      domain: node.domain,
      ...(tags ? { tags: node.domain } : {}),
      ...(!tags || node.scope === undefined ? {} : { scope: node.scope }),
      confidence: node.confidence,
      source: node.source,
      triggers: node.triggers,
      filePath: node.filePath,
    })),
    edges: payload.edges,
    meta: payload.meta,
  };
}

/**
 * A validator for one topology representation of one publication.
 *
 * Named a *weak* tag on purpose: the payload carries a `generatedAt` clock, which
 * changes between two reads of the same publication. The graph it describes is
 * identical, so the tag must survive that clock — a strong tag would have to
 * change on every request and would validate nothing.
 */
export function topologyEtag(...parts: readonly string[]): string {
  const digest = createHash("sha256").update(["x-sage-topology/1", ...parts].join("\n")).digest("hex");
  return `W/"topo-${digest.slice(0, 40)}"`;
}

/** The `If-None-Match` comparison (RFC 9110 §13.1.2), which is weak on both sides. */
export function ifNoneMatchSatisfies(header: string | undefined, etag: string): boolean {
  if (header === undefined) return false;
  const target = stripWeak(etag);
  for (const element of header.split(",")) {
    const candidate = element.trim();
    if (candidate === "*") return true;
    if (candidate !== "" && stripWeak(candidate) === target) return true;
  }
  return false;
}

function stripWeak(tag: string): string {
  return tag.startsWith("W/") ? tag.slice(2) : tag;
}

/** Native publication identity as ETag input; the KB UUID is part of the basis, not a hint. */
export function publicationKey(basis: PublicationBasis): string {
  return [basis.kbUuid, basis.version, basis.manifestSha256].join("\n");
}

/** Either a `304` decision or the representation to build. */
export type FixtureTopology =
  | { notModified: true; etag: string }
  | { notModified: false; etag: string; publication: string; payload: VizTopologyPayload };

/**
 * Topology for a Markdown KB, decided by its source files.
 *
 * Concept files are this authority's truth, and the generated `graph.json` /
 * `MANIFEST.md` are only what the last rebuild saw — a body-only edit updates no
 * projection at all. So the validator is a *source fingerprint*: the sorted
 * concept paths plus each file's identity, size and timestamps. That decides an
 * unchanged conditional read before a single concept file is parsed, while any
 * ordinary edit, creation, deletion or atomic replace changes it — including a
 * body-only edit, which leaves the topology identical but must still refresh a
 * client that reuses this validator for prose.
 *
 * A miss rebuilds through `buildVizPayload`, the same loader `/api/viz` uses, so
 * no projection and no second manifest parser can be behind the answer.
 *
 * Deliberate limit: a rewrite that preserves inode, size and both timestamps
 * keeps the validator, and this mode does not hash every concept body per request
 * to catch it. That is a development fixture trade; the native path proves its
 * basis against the database's own publication instead.
 */
export async function readFixtureTopology(
  ctx: KbContext,
  representation: string,
  ifNoneMatch: string | undefined,
  tags = false,
): Promise<FixtureTopology> {
  const publication = await conceptTreeFingerprint(ctx);
  const etag = topologyEtag(basename(ctx.root), representation, publication);
  if (ifNoneMatchSatisfies(ifNoneMatch, etag)) return { notModified: true, etag };
  const payload = vizTopologyFromViz(await buildVizPayload(ctx, tags), tags);
  if (tags && publication !== await conceptTreeFingerprint(ctx)) throw new ApiError(503, "Knowledge base changed during topology read");
  return { notModified: false, etag, publication, payload };
}

/**
 * Stat identity of the whole concept tree, in a stable order.
 *
 * Only metadata is read: no concept file is opened, so this is cheap enough to run
 * on every conditional request, and it still notices every write the fixture
 * authority can make.
 */
export async function conceptTreeFingerprint(ctx: KbContext): Promise<string> {
  const root = join(ctx.root, "concepts");
  const fingerprint = createHash("sha256");
  for (const file of (await conceptFiles(root, "")).sort()) {
    const info = await stat(join(root, file), { bigint: true });
    fingerprint.update(`${file}\0${info.size}\0${info.ino}\0${info.mtimeNs}\0${info.ctimeNs}\n`);
  }
  return fingerprint.digest("hex");
}

async function conceptFiles(directory: string, prefix: string): Promise<string[]> {
  let entries: Dirent[];
  try {
    entries = await readdir(directory, { withFileTypes: true });
  } catch {
    return [];
  }
  const files: string[] = [];
  for (const entry of entries) {
    const relative = prefix === "" ? entry.name : `${prefix}/${entry.name}`;
    if (entry.isDirectory()) files.push(...await conceptFiles(join(directory, entry.name), relative));
    else if (entry.isFile() && entry.name.endsWith(".md")) files.push(relative);
  }
  return files;
}
