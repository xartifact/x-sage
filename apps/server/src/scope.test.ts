import { expect, spyOn, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createApp } from "./app.ts";
import { connectNativeTermReader } from "./native-term-reader.ts";

test("fixture writes preserve ordered tags and scope, and per-KB defaults govern search and topology", async () => {
  const root = await mkdtemp(join(tmpdir(), "sage-scope-"));
  const registryPath = join(root, "registry.json");
  const app = createApp({ kbRoot: root, registryPath });
  const tags = ["physics", "education"];
  const create = (id: string, fields: object) => app.request("/api/concepts", {
    method: "POST", headers: { "content-type": "application/json" },
    body: JSON.stringify({ frontmatter: { id, atom: "model", layer: 1, source: "domain",
      confidence: "confirmed", triggers: ["model"], ...fields }, body: "example" }),
  });
  try {
    await writeFile(registryPath, JSON.stringify({ knowledgeBases: [{ id: "demo", path: ".", name: "Demo", defaultScopeMode: "exact" }] }));
    expect((await create("a", { domain: tags, scope: "science" })).status).toBe(201);
    expect((await create("b", { tags, scope: "science.physics", edges: [{ type: "enables", target: "a" }] })).status).toBe(201);
    expect((await create("c", { tags, domain: tags, scope: "science-fiction" })).status).toBe(201);
    expect((await create("d", { domain: tags })).status).toBe(201);
    expect((await create("e", { tags, domain: [...tags].reverse() })).status).toBe(400);
    const search = async (query: string) => (await app.request("/api/search?q=model" + query)).json() as Promise<any>;
    expect((await search("")).results.map((r: { id: string }) => r.id)).toEqual(["a", "b", "c", "d"]);
    expect((await search("&scope=science&scopeMode=subtree")).results.map((r: { id: string }) => r.id)).toEqual(["a", "b"]);
    expect(await search("&scope=science")).toMatchObject({ scopeMode: "exact", results: [{ id: "a" }] });
    const topology = "/api/viz?view=topology&scope=science";
    const first = await app.request(topology);
    const current = await search("&scope=science");
    expect(typeof current.publication).toBe("string");
    expect(await first.json()).toMatchObject({ publication: current.publication, scopeMode: "exact", meta: { conceptCount: 1, assertedEdgeCount: 0 } });
    const headers = { "if-none-match": first.headers.get("etag")! };
    const cached = await app.request(topology + "&scopeMode=exact", { headers });
    expect(cached.status).toBe(304);
    expect(cached.headers.get("x-sage-scope")).toBe("science");
    expect(cached.headers.get("x-sage-scope-mode")).toBe("exact");
    const expanded = await app.request(topology + "&scopeMode=subtree", { headers });
    expect(expanded.status).toBe(200);
    expect(await expanded.json()).toMatchObject({ scopeMode: "subtree", meta: { conceptCount: 2, assertedEdgeCount: 1 } });
    for (const suffix of ["&scopeMode=exact", "&scope=a&scopeMode=typo", "&scope=a..b", "&scope=", "&scope=a&scope=b"]) {
      expect((await app.request("/api/search?q=model" + suffix)).status).toBe(400);
    }
    for (const id of ["a", "b", "c", "d"]) {
      const response = await app.request("/api/concepts/" + id + "/body?format=json&scopeFields=true");
      expect(await response.json()).toMatchObject({ frontmatter: { tags, domain: tags } });
    }
    const legacy = await app.request("/api/concepts/d/body");
    const explicitJson = await app.request("/api/concepts/d/body?format=json");
    expect(await legacy.text()).toBe(await explicitJson.text());
    expect((await (await app.request("/api/concepts/d/body?format=json")).json() as any).frontmatter).not.toHaveProperty("tags");
    expect((await app.request("/api/concepts/b?scope=science")).status).toBe(404);
    expect((await create("new-child", { tags, scope: "science.physics" })).status).toBe(201);
    const newer = await search("&scope=science");
    expect(newer.publication).not.toBe(current.publication);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("gateway calls bounded scoped HTTP endpoints and fails closed on older replies", async () => {
  const kbUuid = "12".repeat(16);
  const token = "ab".repeat(32);
  const reader = connectNativeTermReader({ url: "http://127.0.0.1:9181", kbUuid, kbSlug: "demo", token });
  const app = createApp({ kbRoot: "/unused", nativeTermReader: { knowledgeBases: [
    { id: "demo", name: "Demo", isDefault: true, defaultScopeMode: "exact", reader },
  ] } });
  let old = false;
  let budget = false;
  let outOfRange = false;
  const seen: string[] = [];
  const fetcher = spyOn(globalThis, "fetch").mockImplementation((async (input: URL, init: RequestInit) => {
    const url = new URL(input);
    expect(url.searchParams.get("scope")).toBe("science");
    expect(url.searchParams.get("kb")).toBe("demo");
    expect(new Headers(init.headers).get("authorization")).toBe("Bearer " + token);
    const mode = url.searchParams.get("scopeMode");
    seen.push(url.pathname + "/" + mode);
    const selection = old ? {} : { scope: "science", scopeMode: mode };
    expect(url.searchParams.get("publication")).toBe("true");
    const hit = { id: "a", atom: "model", layer: 1, source: "domain", confidence: "confirmed",
      triggers: ["a"], scope: outOfRange ? "science-fiction" : "science", tags: ["p"], domain: ["p"] };
    const value = url.pathname === "/api/search" ? { ...selection, keyword: "model", results: [hit] }
      : { ...selection, nodes: [], edges: [] };
    const basis = { kbUuid, version: "1", manifestSha256: "cd".repeat(32) };
    const payload = budget ? { error: { code: "ERROR_CODE_BUDGET", message: "INDEX_NOT_READY" } }
      : old ? value : { basis, value };
    const body = JSON.stringify(payload);
    return new Response(body, { status: budget ? 503 : 200, headers: { "content-type": "application/json", "content-length": String(body.length) } });
  }) as typeof fetch);
  try {
    const search = "/api/search?scope=science&q=model";
    const topology = "/api/viz?view=topology&scope=science";
    const match = await app.request(search);
    expect(match.status).toBe(200);
    expect(match.headers.get("x-sage-scope-mode")).toBe("exact");
    expect(await match.json()).toMatchObject({ results: [{ scope: "science", tags: ["p"] }] });
    const first = await app.request(topology + "&scopeMode=subtree");
    expect(first.status).toBe(200);
    const second = await app.request(topology, { headers: { "if-none-match": first.headers.get("etag")! } });
    expect(second.status).toBe(200);
    outOfRange = true;
    expect((await app.request(search)).status).toBe(503);
    old = true;
    expect((await app.request(search)).status).toBe(503);
    expect((await app.request(topology)).status).toBe(503);
    budget = true;
    expect(await (await app.request(search)).json()).toEqual({ error: "INDEX_NOT_READY" });
    expect(seen).toEqual(["/api/search/exact", "/api/viz/subtree", "/api/viz/exact", "/api/search/exact", "/api/search/exact", "/api/viz/exact", "/api/search/exact"]);
  } finally {
    fetcher.mockRestore();
  }
});

test("scoped semantic graph retains a committed witness outside its displayed endpoints", async () => {
  const kbUuid = "12".repeat(16);
  const selection = { scope: "science", scopeMode: "exact" };
  const nodes = ["a", "b"].map(id => ({ id, atom: id, layer: 1, domain: ["test"], scope: "science",
    confidence: "confirmed", filePath: `concepts/L1-core/${id}.md` }));
  const edge = { from: "a", target: "b", type: "depends-on", confidence: "confirmed", derived: ["outside"] };
  const reader = connectNativeTermReader({ url: "http://127.0.0.1:9181", kbUuid, kbSlug: "demo", token: "ab".repeat(32) });
  const app = createApp({ kbRoot: "/unused", nativeTermReader: reader });
  const fetcher = spyOn(globalThis, "fetch").mockImplementation((async (url: URL) => {
    expect(url.searchParams.get("publication")).toBe("true");
    expect(url.searchParams.get("scopeMode")).toBe("exact");
    const value = url.pathname === "/api/graph"
      ? { ...selection, nodes, edges: [edge] }
      : { ...selection, nodes: nodes.map(node => ({ ...node, source: "personal", triggers: [], molecule: node.id })), edges: [] };
    const body = JSON.stringify({ basis: { kbUuid, version: "1", manifestSha256: "cd".repeat(32) }, value });
    return new Response(body, { headers: { "content-type": "application/json", "content-length": String(body.length) } });
  }) as typeof fetch);
  try {
    const response = await app.request("/api/graph?semantic=true&scope=science&scopeMode=exact");
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ nodes: [{ id: "a" }, { id: "b" }], edges: [edge], meta: { conceptCount: 2, edgeCount: 1 } });
    const viz = await app.request("/api/viz?scope=science&scopeMode=exact");
    expect(await viz.json()).toMatchObject({ ...selection, nodes: [{ molecule: "a" }, { molecule: "b" }], meta: { assertedEdgeCount: 0 } });
  } finally {
    fetcher.mockRestore();
  }
});

test("direct native text validates scope without reading the full document; stale peers cannot claim mismatch", async () => {
  const kbUuid = "12".repeat(16);
  const reader = connectNativeTermReader({ kbUuid, kbSlug: "demo", token: "ab".repeat(32), url: "http://127.0.0.1:9181" });
  const app = createApp({ kbRoot: "/unused", nativeTermReader: reader });
  let mode: "match" | "mismatch" | "legacy" = "match";
  const fetcher = spyOn(globalThis, "fetch").mockImplementation((async (url: URL, init: RequestInit) => {
    expect(url.pathname).toEndWith("/ReadTermText");
    const query = JSON.parse(String(init.body));
    expect(query.scope).toBe("science");
    const value = mode === "mismatch" ? { error: { code: "ERROR_CODE_INVALID_ARGUMENT", message: "SCOPE_MISMATCH" } }
      : { basis: { kbUuid, version: "1", manifestSha256: "cd".repeat(32) }, key: { kind: 1, id: "1" },
          revision: "1", slug: "a", atom: "atom", body: "body", ...(mode === "match" ? { scope: "science" } : {}) };
    const body = JSON.stringify(value);
    return new Response(body, { status: mode === "mismatch" ? 404 : 200, headers: { "content-length": String(body.length) } });
  }) as typeof fetch);
  try {
    const url = "/api/concepts/a/body?format=markdown&scope=science";
    const success = await app.request(url);
    expect(await success.text()).toBe("body");
    expect(success.headers.get("x-sage-scope-mode")).toBe("exact");
    mode = "legacy";
    expect((await app.request(url)).status).toBe(503);
    mode = "mismatch";
    expect((await app.request(url)).status).toBe(404);
  } finally {
    fetcher.mockRestore();
  }
});

test("public reviewed-create uses the proposal role and persists the exact tag order in its draft", async () => {
  const kbUuid = "12".repeat(16);
  const propose = "bb".repeat(32);
  const reader = connectNativeTermReader({ kbUuid, kbSlug: "demo", token: "ab".repeat(32), proposalProposeToken: propose, url: "http://127.0.0.1:9181" });
  const app = createApp({ kbRoot: "/unused", nativeTermReader: reader });
  const tags = ["second", "first"];
  const fetcher = spyOn(globalThis, "fetch").mockImplementation((async (url: URL, init: RequestInit) => {
    expect(url.pathname).toEndWith("/SubmitProposal");
    expect(new Headers(init.headers).get("authorization")).toBe("Bearer " + propose);
    const request = JSON.parse(String(init.body));
    expect(request.envelope.readSet).toEqual([]);
    expect(request.envelope).not.toHaveProperty("expectVersion");
    expect(request.payload.termCreate).toMatchObject({ scope: "science.physics", tags, domains: tags, reason: "review" });
    const data = { outcome: { committed: { recorded: { affected: [{ key: { kind: 7, id: "8" } }] } } } };
    const body = JSON.stringify(data);
    return new Response(body, { headers: { "content-length": String(body.length) } });
  }) as typeof fetch);
  try {
    const response = await app.request("/api/proposals", { method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ kind: "term-create", reason: "review", body: "body", frontmatter: {
        id: "a", atom: "atom", layer: 1, confidence: "confirmed", source: "domain", triggers: ["a"], scope: "science.physics", tags,
      } }) });
    expect(response.status).toBe(201);
    expect(await response.json()).toEqual({ id: "prp_8" });
  } finally {
    fetcher.mockRestore();
  }
});

test("individual review binds the displayed native revision and payload to the named proposal", async () => {
  const kbUuid = "12".repeat(16);
  const payloadSha256 = "34".repeat(32);
  const token = "ab".repeat(32);
  const review = "bc".repeat(32);
  const reader = connectNativeTermReader({ kbUuid, kbSlug: "demo", token, proposalReviewToken: review, url: "http://127.0.0.1:9181" });
  const app = createApp({ kbRoot: "/unused", nativeTermReader: reader });
  const proposal = { id: "prp_8", revision: "3", status: "pending", kind: "term-create" };
  const key = { kind: 7, id: "8" };
  let decisions = 0;
  const fetcher = spyOn(globalThis, "fetch").mockImplementation((async (url: URL, init: RequestInit) => {
    let value;
    if (url.pathname === "/api/knowledge/proposals/prp_8") {
      expect(url.searchParams.get("preview")).toBe("true");
      expect(new Headers(init.headers).get("authorization")).toBe("Bearer " + token);
      value = { kbUuid, proposal, payloadSha256, preview: { kind: "term-create", slug: "new-term" } };
    } else {
      expect(url.pathname).toEndWith("/ReviewProposal");
      expect(new Headers(init.headers).get("authorization")).toBe("Bearer " + review);
      const request = JSON.parse(String(init.body));
      expect(request.envelope).not.toHaveProperty("expectVersion");
      expect(request.envelope.readSet).toEqual([{ key, revision: "3" }]);
      expect(request.payload.termCreate).toEqual({ proposal: key, decision: 2, note: "reviewed" });
      decisions++;
      value = { outcome: { committed: { recorded: { affected: [{ key }] } } } };
    }
    const data = JSON.stringify(value);
    return new Response(data, { headers: { "content-length": String(data.length), "content-type": "application/json" } });
  }) as typeof fetch);
  const decide = (revision: string, digest: string) => app.request("/api/proposals/prp_8/review", {
    method: "POST", headers: { "content-type": "application/json" },
    body: JSON.stringify({ decision: "reject", note: "reviewed", revision, payloadSha256: digest }),
  });
  try {
    expect((await decide("2", payloadSha256)).status).toBe(409);
    expect((await decide("3", "00".repeat(32))).status).toBe(409);
    expect(decisions).toBe(0);
    const response = await decide("3", payloadSha256);
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ id: "prp_8", status: "rejected" });
    expect(decisions).toBe(1);
  } finally { fetcher.mockRestore(); }
});
