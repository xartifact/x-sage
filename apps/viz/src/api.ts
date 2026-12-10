import type { GraphData } from "./types";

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

export async function fetchConceptBody(kb: string, slug: string, token: string, signal: AbortSignal): Promise<string> {
  const value = await api(kb, `/concepts/${encodeURIComponent(slug)}/body`, "GET", undefined, token, signal);
  if (value?.conceptId !== slug || typeof value.body !== "string") throw new Error("概念正文响应无效");
  return value.body;
}

export interface TopologySnapshot {
  data: GraphData;
  etag: string | null;
}

export async function fetchTopology(
  kb: string, token: string, previous: TopologySnapshot | null, signal: AbortSignal,
): Promise<TopologySnapshot> {
  const res = await request(kb, "/viz?view=topology", "GET", undefined, token, signal,
    previous?.etag ? { "If-None-Match": previous.etag } : undefined);
  if (res.status === 304) {
    if (!previous?.etag) throw new Error("图谱缺少可复用的版本");
    return previous;
  }
  const etag = res.headers.get("ETag");
  if (res.ok && etag && previous?.etag === etag) return previous;
  const data = await readJson(res);
  if (!Array.isArray(data?.nodes) || !Array.isArray(data.edges)) throw new Error("图谱数据格式无效");
  return { data, etag };
}
