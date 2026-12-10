import { afterAll, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { createApp } from "./app.ts";
import { connectNativeTermReader } from "./native-term-reader.ts";

/**
 * `GET /api/viz?view=topology` — the graph without prose, and its validator.
 *
 * Two contracts are pinned here, because both fail silently if they regress:
 * the topology payload never carries a term body, and a conditional read on an
 * unchanged publication answers `304` without rebuilding the graph or loading a
 * single body.
 */

const MARKDOWN_KB = await mkdtemp(join(tmpdir(), "x-sage-topology-"));

function conceptFile(id: string, atom: string, body: string): string {
  return `---
id: ${id}
atom: "${atom}"
layer: 0
domain: [test]
confidence: confirmed
source: synthesis
triggers: [${id}-trigger]
edges: []
---

# ${id}

${body}
`;
}

async function writeConcept(id: string, atom: string, body: string): Promise<void> {
  const directory = join(MARKDOWN_KB, "concepts", "L0-axioms");
  await mkdir(directory, { recursive: true });
  await writeFile(join(directory, `${id}.md`), conceptFile(id, atom, body));
}

await writeConcept("agent", "一个主体", "# 原样正文\n");
await writeConcept("context", "一个语境", "# 语境正文\n");

afterAll(async () => {
  await rm(MARKDOWN_KB, { recursive: true, force: true });
});

const markdown = createApp({ kbRoot: MARKDOWN_KB });

async function json(response: Response): Promise<any> {
  return response.json();
}

test("markdown topology is the graph without molecules, and it validates", async () => {
  const res = await markdown.request("/api/viz?view=topology");
  expect(res.status).toBe(200);
  const body = await json(res);
  expect(body.nodes).toHaveLength(2);
  expect(body.nodes[0]).toEqual({
    id: "agent",
    atom: "一个主体",
    layer: 0,
    domain: ["test"],
    confidence: "confirmed",
    source: "synthesis",
    triggers: ["agent-trigger"],
    filePath: "concepts/L0-axioms/agent.md",
  });
  expect(body.meta).toMatchObject({ conceptCount: 2, assertedEdgeCount: 0 });
  const etag = res.headers.get("etag");
  expect(etag).toStartWith('W/"topo-');
  expect(res.headers.get("cache-control")).toBe("no-cache");

  const repeated = await markdown.request("/api/viz?view=topology", { headers: { "if-none-match": etag! } });
  expect(repeated.status).toBe(304);
  expect(await repeated.text()).toBe("");
  expect(repeated.headers.get("etag")).toBe(etag);

  // A validator belongs to one representation: the stats text must not be
  // served out of a cached JSON copy.
  const text = await markdown.request("/api/viz?view=topology&format=text", {
    headers: { "if-none-match": etag! },
  });
  expect(text.status).toBe(200);
  expect(text.headers.get("etag")).not.toBe(etag);
});

test("a cross-origin visualizer can read the ETag and revalidate its topology", async () => {
  const origin = "https://viz.example";
  const app = createApp({ kbRoot: MARKDOWN_KB, corsOrigin: origin });
  const path = "/api/viz?view=topology";
  const preflight = await app.request(path, {
    method: "OPTIONS",
    headers: { origin, "access-control-request-method": "GET", "access-control-request-headers": "if-none-match" },
  });
  expect(preflight.status).toBe(204);
  expect(preflight.headers.get("access-control-allow-origin")).toBe(origin);
  expect(preflight.headers.get("access-control-allow-headers")?.toLowerCase()).toContain("if-none-match");

  const first = await app.request(path, { headers: { origin } });
  expect(first.status).toBe(200);
  const etag = first.headers.get("etag")!;
  expect(etag).toStartWith('W/"topo-');
  const repeated = await app.request(path, { headers: { origin, "if-none-match": etag } });
  expect(repeated.status).toBe(304);
  for (const response of [first, repeated]) {
    expect(response.headers.get("access-control-allow-origin")).toBe(origin);
    expect(response.headers.get("access-control-expose-headers")?.toLowerCase().split(",")).toContain("etag");
    expect(response.headers.get("etag")).toBe(etag);
  }
});

test("a body-only edit refreshes the validator, and an unchanged read stays 304", async () => {
  const first = await markdown.request("/api/viz?view=topology");
  const etag = first.headers.get("etag")!;
  const before = await json(first);

  // No projection exists in this fixture, and none is needed: concept files are
  // the authority, so a body-only edit cannot leave a stale topology behind.
  await writeConcept("agent", "一个主体", "# 改写后的正文\n");
  const edited = await markdown.request("/api/viz?view=topology", { headers: { "if-none-match": etag } });
  expect(edited.status).toBe(200);
  const after = await json(edited);
  const next = edited.headers.get("etag")!;
  expect(next).not.toBe(etag);
  // The topology itself did not change; only the prose did.
  expect(after.nodes).toEqual(before.nodes);

  const repeated = await markdown.request("/api/viz?view=topology", { headers: { "if-none-match": next } });
  expect(repeated.status).toBe(304);
});

test("adding and deleting a concept both invalidate the validator", async () => {
  const etag = (await markdown.request("/api/viz?view=topology")).headers.get("etag")!;

  await writeConcept("decision", "一个决策", "# 决策正文\n");
  const added = await markdown.request("/api/viz?view=topology", { headers: { "if-none-match": etag } });
  expect(added.status).toBe(200);
  expect((await json(added)).meta.conceptCount).toBe(3);
  const afterAdd = added.headers.get("etag")!;
  expect(afterAdd).not.toBe(etag);

  await unlink(join(MARKDOWN_KB, "concepts", "L0-axioms", "decision.md"));
  const removed = await markdown.request("/api/viz?view=topology", { headers: { "if-none-match": afterAdd } });
  expect(removed.status).toBe(200);
  expect((await json(removed)).meta.conceptCount).toBe(2);
});

test("an unknown view is a client error, and the full payload is unchanged", async () => {
  const invalid = await markdown.request("/api/viz?view=everything");
  expect(invalid.status).toBe(400);
  expect(await json(invalid)).toEqual({ error: "Invalid view: everything. Must be topology" });

  const full = await markdown.request("/api/viz");
  expect(full.status).toBe(200);
  expect(full.headers.get("etag")).toBeNull();
  expect((await json(full)).nodes[0].molecule).toContain("正文");
});

// ---- native: the validator is the database's own publication -------------

const basis = { kbUuid: "7".repeat(32), version: "1", manifestSha256: "a".repeat(64) };

function nativeDatabase(kbUuid: string, current: typeof basis) {
  const methods: string[] = [];
  const worker = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request) {
      const method = new URL(request.url).pathname.split("/").at(-1)!;
      methods.push(method);
      const data = method === "Handshake" ? {
        profile: "legacy-v1",
        sourceIdentity: "f".repeat(64),
        capabilities: ["read"],
        limits: { maxPayloadBytes: 262144, maxRefs: 65, maxAtomBytes: 1024 },
        basis: current,
      } : method === "ReadGraphSnapshot" ? {
        basis: current,
        terms: [{
          slug: "agent", atom: "一个主体", layer: 0, domains: ["test"],
          confidence: "confirmed", source: "synthesis", triggers: ["主体"],
          key: { kind: 1, id: "1" }, revision: "1",
        }],
        assertions: [],
      } : {
        error: { code: "ERROR_CODE_UNSUPPORTED" },
      };
      const body = JSON.stringify(data);
      return new Response(body, {
        status: method === "Handshake" || method === "ReadGraphSnapshot" ? 200 : 400,
        headers: { "content-type": "application/json", "content-length": String(Buffer.byteLength(body)) },
      });
    },
  });
  const reader = connectNativeTermReader({
    url: worker.url.origin, kbUuid, kbSlug: "default", token: "d".repeat(64),
  });
  const app = createApp({ kbRoot: "/nonexistent-local-kb", nativeTermReader: reader });
  return { app, worker, methods, reader };
}

test("native topology proves its basis with the handshake before answering 304", async () => {
  const database = nativeDatabase(basis.kbUuid, { ...basis });
  try {
    const first = await database.app.request("/api/viz?view=topology");
    expect(first.status).toBe(200);
    const payload = await json(first);
    expect(payload.nodes).toEqual([{
      id: "agent", atom: "一个主体", layer: 0, domain: ["test"], confidence: "confirmed",
      source: "synthesis", triggers: ["主体"], filePath: "concepts/L0-axioms/agent.md",
    }]);
    expect(first.headers.get("cache-control")).toBe("no-cache");
    const etag = first.headers.get("etag")!;
    expect(etag).toStartWith('W/"topo-');
    // No body read, and no handshake on an unconditional read.
    expect(database.methods).toEqual(["ReadGraphSnapshot"]);

    database.methods.length = 0;
    const repeated = await database.app.request("/api/viz?view=topology", {
      headers: { "if-none-match": etag },
    });
    expect(repeated.status).toBe(304);
    expect(await repeated.text()).toBe("");
    expect(repeated.headers.get("etag")).toBe(etag);
    // One cheap authenticated call decides it: no graph rebuild, no body load.
    expect(database.methods).toEqual(["Handshake"]);
  } finally {
    database.worker.stop(true);
  }
});

test("a newer native publication answers with the new payload and tag", async () => {
  const published = { ...basis };
  const database = nativeDatabase(basis.kbUuid, published);
  try {
    const first = await database.app.request("/api/viz?view=topology");
    const stale = first.headers.get("etag")!;

    published.version = "2";
    published.manifestSha256 = "b".repeat(64);
    database.methods.length = 0;
    const second = await database.app.request("/api/viz?view=topology", {
      headers: { "if-none-match": stale },
    });
    expect(second.status).toBe(200);
    const etag = second.headers.get("etag")!;
    expect(etag).not.toBe(stale);
    expect(database.methods).toEqual(["Handshake", "ReadGraphSnapshot"]);

    const repeated = await database.app.request("/api/viz?view=topology", {
      headers: { "if-none-match": etag },
    });
    expect(repeated.status).toBe(304);
  } finally {
    database.worker.stop(true);
  }
});

test("a database answering for another KB cannot validate a copy", async () => {
  const impostor = nativeDatabase(basis.kbUuid, { ...basis, kbUuid: "8".repeat(32) });
  try {
    const res = await impostor.app.request("/api/viz?view=topology", {
      headers: { "if-none-match": 'W/"topo-whatever"' },
    });
    expect(res.status).toBe(503);
    expect(await json(res)).toEqual({ error: "Database unavailable" });
  } finally {
    impostor.worker.stop(true);
  }
});

test("a validator from one knowledge base does not validate another", async () => {
  const first = nativeDatabase(basis.kbUuid, { ...basis });
  const second = nativeDatabase("9".repeat(32), { ...basis, kbUuid: "9".repeat(32) });
  const app = createApp({
    kbRoot: "/nonexistent-local-kb",
    nativeTermReader: {
      knowledgeBases: [
        { id: "alpha", name: "alpha", isDefault: true, reader: first.reader },
        { id: "beta", name: "beta", isDefault: false, reader: second.reader },
      ],
    },
  });
  try {
    const alpha = await app.request("/api/viz?view=topology");
    expect(alpha.status).toBe(200);
    const etag = alpha.headers.get("etag")!;

    const beta = await app.request("/api/viz?view=topology&kb=beta", { headers: { "if-none-match": etag } });
    expect(beta.status).toBe(200);
    expect(beta.headers.get("etag")).not.toBe(etag);
    expect(second.methods).toContain("ReadGraphSnapshot");
  } finally {
    first.worker.stop(true);
    second.worker.stop(true);
  }
});

test("a credential without read capability cannot validate, cold or warm", async () => {
  // The Rust handshake answers any capability, so the adapter must check that the
  // identity it used may actually read — otherwise a review-only grant could prove
  // a copy current that it is not allowed to fetch.
  const methods: string[] = [];
  const worker = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request) {
      const method = new URL(request.url).pathname.split("/").at(-1)!;
      methods.push(method);
      const refused = method === "ReadGraphSnapshot";
      const data = method === "Handshake"
        ? { profile: "legacy-v1", sourceIdentity: "f".repeat(64), capabilities: ["review"], basis: { ...basis } }
        : { error: { code: "ERROR_CODE_UNAUTHORIZED" } };
      const body = JSON.stringify(data);
      return new Response(body, {
        status: refused ? 403 : 200,
        headers: { "content-type": "application/json", "content-length": String(Buffer.byteLength(body)) },
      });
    },
  });
  const app = createApp({
    kbRoot: "/nonexistent-local-kb",
    nativeTermReader: connectNativeTermReader({
      url: worker.url.origin, kbUuid: basis.kbUuid, kbSlug: "default", token: "e".repeat(64),
    }),
  });
  try {
    for (const headers of [{ "if-none-match": 'W/"topo-anything"' }, {}]) {
      methods.length = 0;
      const res = await app.request("/api/viz?view=topology", { headers });
      expect(res.status).toBe(503);
      expect(await json(res)).toEqual({ error: "Database unavailable" });
    }
  } finally {
    worker.stop(true);
  }
});

test("an older peer without a basis falls back to an authorized snapshot", async () => {
  const methods: string[] = [];
  const worker = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request) {
      const method = new URL(request.url).pathname.split("/").at(-1)!;
      methods.push(method);
      // A deployment that predates the handshake basis: no `basis` key at all.
      const data = method === "Handshake" ? {
        profile: "legacy-v1", sourceIdentity: "f".repeat(64), capabilities: ["read"],
        limits: { maxPayloadBytes: 262144, maxRefs: 65, maxAtomBytes: 1024 },
      } : {
        basis: { ...basis },
        terms: [{
          slug: "agent", atom: "一个主体", layer: 0, domains: ["test"],
          confidence: "confirmed", source: "synthesis", triggers: ["主体"],
          key: { kind: 1, id: "1" }, revision: "1",
        }],
        assertions: [],
      };
      const body = JSON.stringify(data);
      return new Response(body, {
        status: 200,
        headers: { "content-type": "application/json", "content-length": String(Buffer.byteLength(body)) },
      });
    },
  });
  const app = createApp({
    kbRoot: "/nonexistent-local-kb",
    nativeTermReader: connectNativeTermReader({
      url: worker.url.origin, kbUuid: basis.kbUuid, kbSlug: "default", token: "c".repeat(64),
    }),
  });
  try {
    const res = await app.request("/api/viz?view=topology", { headers: { "if-none-match": 'W/"topo-anything"' } });
    expect(res.status).toBe(200);
    expect((await json(res)).meta.conceptCount).toBe(1);
    expect(res.headers.get("etag")).toStartWith('W/"topo-');
    expect(methods).toEqual(["Handshake", "ReadGraphSnapshot"]);
  } finally {
    worker.stop(true);
  }
});

test("an edge-only publication changes the validator even with the same manifest", async () => {
  const published = { ...basis };
  const database = nativeDatabase(basis.kbUuid, published);
  try {
    const first = await database.app.request("/api/viz?view=topology");
    const tag = first.headers.get("etag")!;

    // A new authored relation commits a version; the manifest file can be
    // byte-identical, so a manifest digest alone would hide the change.
    published.version = "2";
    const second = await database.app.request("/api/viz?view=topology", { headers: { "if-none-match": tag } });
    expect(second.status).toBe(200);
    expect(second.headers.get("etag")).not.toBe(tag);
  } finally {
    database.worker.stop(true);
  }
});
