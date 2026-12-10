import { createHash } from "node:crypto";
import { expect, test } from "bun:test";

import { createApp } from "./app.ts";
import { connectNativeTermReader } from "./native-term-reader.ts";

const basis = { kbUuid: "7".repeat(32), version: "1", manifestSha256: "a".repeat(64) };
const markdown = "---\nid: agent\natom: a concept\nlayer: 0\ndomain: [test]\nconfidence: confirmed\nsource: personal\ntriggers: [agent]\n---\n\n# Text\n";
const original = {
  bytesBase64: Buffer.from(markdown).toString("base64"),
  sha256: createHash("sha256").update(markdown).digest("hex"),
  length: String(Buffer.byteLength(markdown)),
};
const node = {
  id: "agent",
  atom: "a concept",
  layer: 0,
  domain: ["test"],
  confidence: "confirmed",
  filePath: "concepts/L0-axioms/agent.md",
};

function fixture(change: {
  bodyBasis?: typeof basis; changedEdge?: boolean; changedSource?: boolean; missingSource?: boolean;
  body?: string; publicationSlug?: string; bodySlug?: string;
}) {
  const methods: string[] = [];
  const worker = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const url = new URL(request.url);
      methods.push(url.pathname);
      expect(request.headers.get("authorization")).toBe(`Bearer ${"f".repeat(64)}`);
      if (url.pathname === "/api/concepts/agent") {
        expect(request.method).toBe("GET");
        expect(url.searchParams.get("publication")).toBe("true");
        const strategy = url.searchParams.get("strategy");
        const visited = change.changedEdge && !strategy ? ["agent", "neighbor"] : ["agent"];
        const edges = change.changedEdge ? [{ type: "part-of", target: "neighbor", confidence: "confirmed" }] : [];
        return Response.json({ basis, value: {
          concept: change.publicationSlug ?? "agent", strategy, depth: Number(url.searchParams.get("depth") ?? (strategy ? 2 : 1)),
          node, triggers: ["agent"], visited, requires: ["prereq"], loadNext: [],
          neighbors: visited.slice(1).map(id => ({ node: { ...node, id }, requires: [], loadNext: [] })),
          directEdges: visited.length === 1 ? [] : edges.map(edge => ({ from: "agent", ...edge })),
          document: { source: "personal", edges },
        } });
      }
      expect(url.pathname).toBe("/sage.v1.SageCommandService/ReadTermActivation");
      expect(request.headers.get("accept")).toBe("application/octet-stream");
      expect(await request.json()).toMatchObject({ slug: "agent", envelope: { kbUuid: basis.kbUuid } });
      const metadata = Buffer.from(JSON.stringify({
        text: { basis: change.bodyBasis ?? basis, key: { kind: 1, id: "1" }, slug: change.bodySlug ?? "agent",
          revision: "1", atom: "a concept" },
        ...(change.missingSource ? {} : {
          original: change.changedSource ? { ...original, sha256: "b".repeat(64) } : original,
        }),
      }));
      const prefix = Buffer.alloc(4);
      prefix.writeUInt32LE(metadata.length);
      return new Response(Buffer.concat([prefix, metadata, Buffer.from(change.body ?? "\n# Text\n")]), {
        headers: { "content-type": "application/octet-stream" },
      });
    },
  });
  const app = createApp({
    kbRoot: "/no-files-for-native-activation",
    nativeTermReader: connectNativeTermReader({
      url: worker.url.origin, kbUuid: basis.kbUuid, kbSlug: "default", token: "f".repeat(64),
    }),
  });
  return { app, methods, worker };
}

test("activation keeps the exact archived spelling only when the current graph and body match", async () => {
  const archived = fixture({});
  try {
    const response = await archived.app.request("/api/concepts/agent?format=markdown");
    expect(response.status).toBe(200);
    expect(await response.text()).toBe(markdown + "\n");
    expect(archived.methods).toEqual(["/api/concepts/agent", "/sage.v1.SageCommandService/ReadTermActivation"]);
  } finally {
    archived.worker.stop(true);
  }

  const newer = fixture({ changedEdge: true });
  try {
    const response = await newer.app.request("/api/concepts/agent?strategy=validation&depth=100");
    expect(response.status).toBe(200);
    const value = await response.json() as { markdown: string };
    expect(value.markdown).not.toBe(markdown);
    expect(value.markdown).toContain("target: neighbor");
    expect(value).toMatchObject({ strategy: "validation", depth: 100, visited: ["agent"], requires: ["prereq"], directEdges: [] });
    expect(value).not.toHaveProperty("document");
  } finally {
    newer.worker.stop(true);
  }

  const withoutOriginal = fixture({ missingSource: true });
  try {
    const response = await withoutOriginal.app.request("/api/concepts/agent?format=markdown");
    expect(response.status).toBe(200);
    expect(await response.text()).toContain("# Text");
  } finally {
    withoutOriginal.worker.stop(true);
  }
});

test("activation rejects changed database identity or unverified source bytes", async () => {
  for (const setting of [
    { bodyBasis: { ...basis, version: "2" } },
    { bodyBasis: { ...basis, manifestSha256: "b".repeat(64) } },
    { publicationSlug: "foreign" },
    { bodySlug: "foreign" },
    { changedSource: true },
  ]) {
    const changed = fixture(setting);
    try {
      const response = await changed.app.request("/api/concepts/agent");
      expect(response.status).toBe(503);
      expect(await response.json()).toEqual({ error: "Database unavailable" });
    } finally {
      changed.worker.stop(true);
    }
  }
});

test("canonical activation carries a full-sized multibyte body outside metadata", async () => {
  const body = "📘".repeat(65_536);
  const { app, methods, worker } = fixture({ body, missingSource: true });
  try {
    const response = await app.request("/api/concepts/agent");
    expect(response.status).toBe(200);
    const value = await response.json() as { molecule: string; markdown: string };
    expect(value.molecule).toBe(body);
    expect(value.markdown).toContain(body);
    expect(methods).toEqual(["/api/concepts/agent", "/sage.v1.SageCommandService/ReadTermActivation"]);
  } finally {
    worker.stop(true);
  }
});
