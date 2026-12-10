import { wholeKb, type GraphData, type ScopeSelection } from "./types";

const base = import.meta.env?.VITE_API_BASE ?? "";

export interface BuildIdentity {
  version: string;
  commitHash: string;
}

export async function fetchBuildIdentity(signal: AbortSignal): Promise<BuildIdentity | null> {
  const url = new URL(`${base}/api/health`, window.location.origin);
  const response = await fetch(url, { signal, cache: "no-store" });
  // The health route also reports the running build while the database is unavailable.
  if (!response.ok && response.status !== 503) return null;
  const value: Partial<BuildIdentity> | null = await response.json();
  return value && typeof value.version === "string" && typeof value.commitHash === "string"
    ? { version: value.version, commitHash: value.commitHash }
    : null;
}

export class ApiError extends Error {
  constructor(message:string, readonly status:number, readonly payload:unknown){super(message);this.name='ApiError';}
}
function request(
  kb: string,
  path: string,
  method = "GET",
  body?: unknown,
  token = "",
  signal?: AbortSignal,
  headers?: Record<string, string>,
) {
  const route = path.startsWith("/sage.v1.SageCommandService/") ? path : `/api${path}`;
  const url = new URL(`${base}${route}`, window.location.origin);
  if (kb) url.searchParams.set("kb", kb);
  return fetch(url, {
    method,
    signal: signal ?? null,
    cache: "no-store",
    headers: {
      "Content-Type": "application/json",
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
      ...headers,
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}

async function readJson(res: Response) {
  if (!res.ok) {
    const value = await res.json().catch(() => null);
    throw new ApiError(value?.error ?? (value ? JSON.stringify(value) : `HTTP ${res.status}`), res.status, value);
  }
  return res.json();
}

export async function api(
  kb: string,
  path: string,
  method = "GET",
  body?: unknown,
  token = "",
  signal?: AbortSignal,
) {
  return readJson(await request(kb, path, method, body, token, signal));
}

export async function fetchConceptBody(kb: string, slug: string, token: string, signal: AbortSignal, scope?: string): Promise<string> {
  const query = new URLSearchParams({ scopeFields: "true" });
  if (scope) query.set("scope", scope);
  const res = await request(kb, `/concepts/${encodeURIComponent(slug)}/body?${query}`, "GET", undefined, token, signal);
  const value = await readJson(res);
  if (scope) verifyScopeHeaders(res, { path: scope, mode: "exact" });
  if (value?.conceptId !== slug || typeof value.body !== "string") throw new Error("概念正文响应无效");
  if (scope && value.frontmatter?.scope !== scope) throw new ScopeProofError("概念正文未确认请求的范围");
  return value.body;
}

export interface TopologySnapshot {
  data: GraphData;
  etag: string | null;
}

function addScope(params: URLSearchParams, selection: ScopeSelection) {
  params.set("scopeFields", "true");
  if (selection.path) {
    params.set("scope", selection.path);
    if (selection.mode !== "default") params.set("scopeMode", selection.mode);
  }
  return params;
}

export class ScopeProofError extends Error {}

function verifyScopeHeaders(res: Response, selection: ScopeSelection, expectedMode?: string) {
  if (!selection.path) return;
  const mode = res.headers.get("X-Sage-Scope-Mode");
  if (res.headers.get("X-Sage-Scope") !== selection.path ||
      (mode !== "exact" && mode !== "subtree") ||
      (selection.mode !== "default" && selection.mode !== mode) ||
      (expectedMode !== undefined && mode !== expectedMode)) {
    throw new ScopeProofError("服务器未确认请求的范围");
  }
}

function verifyScope(data: { scope?: string; scopeMode?: string }, selection: ScopeSelection) {
  if (selection.path && (data.scope !== selection.path ||
      (data.scopeMode !== "exact" && data.scopeMode !== "subtree") ||
      (selection.mode !== "default" && selection.mode !== data.scopeMode))) {
    throw new ScopeProofError("服务器返回的范围与请求不符");
  }
}

export class PublicationMismatch extends Error {
  constructor() { super("搜索结果与图谱版本不一致，请重试搜索。"); }
}

function inScope(path: unknown, root: string, mode: string | undefined) {
  return typeof path === "string" && (path === root || (mode === "subtree" && path.startsWith(root + ".")));
}

export async function searchConcepts(kb: string, token: string, query: string, selection: ScopeSelection,
  graph: GraphData, signal: AbortSignal): Promise<string[]> {
  const params = addScope(new URLSearchParams({ q: query, format: "json" }), selection);
  const res = await request(kb, `/search?${params}`, "GET", undefined, token, signal);
  const data = await readJson(res);
  verifyScopeHeaders(res, selection, data.scopeMode);
  verifyScope(data, selection);
  if (!Array.isArray(data.results)) throw new Error("搜索响应格式无效");
  if (selection.path && (!graph.publication || !data.publication)) throw new Error("服务器未确认范围版本");
  if (data.scopeMode !== graph.scopeMode || data.publication !== graph.publication) throw new PublicationMismatch();
  const nodes = new Map(graph.nodes.map(node => [node.id, node]));
  return data.results.map((row: { id?: unknown; scope?: unknown }) => {
    if (typeof row?.id !== "string") throw new Error("搜索响应格式无效");
    const node = nodes.get(row.id);
    if (!node) throw new PublicationMismatch();
    if (selection.path && node.scope !== row.scope) throw new Error("搜索结果路径与图谱不一致");
    return row.id;
  });
}

export async function fetchTopology(
  kb: string, token: string, previous: TopologySnapshot | null, signal: AbortSignal,
  selection: ScopeSelection = wholeKb,
): Promise<TopologySnapshot> {
  const res = await request(kb, `/viz?${addScope(new URLSearchParams({ view: "topology" }), selection)}`, "GET", undefined, token, signal,
    previous?.etag ? { "If-None-Match": previous.etag } : undefined);
  if (res.status === 304) {
    if (!previous?.etag) throw new Error("图谱缺少可复用的版本");
    verifyScopeHeaders(res, selection, previous.data.scopeMode);
    return previous;
  }
  const etag = res.headers.get("ETag");
  const data = await readJson(res);
  if (!Array.isArray(data?.nodes) || !Array.isArray(data.edges)) throw new Error("图谱数据格式无效");
  verifyScope(data, selection);
  verifyScopeHeaders(res, selection, data.scopeMode);
  if (selection.path && (typeof data.publication !== "string" || !data.publication ||
      !data.nodes.every((node: { scope?: string }) => inScope(node.scope, selection.path, data.scopeMode)))) {
    throw new ScopeProofError("图谱缺少有效的范围或版本");
  }
  if (etag && previous?.etag === etag) return previous;
  return { data, etag };
}
