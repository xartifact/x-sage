import { expect, test } from "bun:test";
import type { NativeTermReader } from "@x-sage/service";
import { createApp } from "./app.ts";

/**
 * A stand-in store that answers one KB. Reads are keyed only by the slug the
 * gateway selected, so a request reaching the wrong database is visible as the
 * wrong body rather than as a passing test.
 */
function database(slug: string, name: string, markdown: string): NativeTermReader {
  return {
    kbSlug: slug,
    kbName: name,
    async readTermText() { return markdown; },
    async readTermDocument() { return null; },
    async readGraphSnapshot() {
      return { graph: { nodes: [], edges: [] }, manifest: [] };
    },
  } as unknown as NativeTermReader;
}

const two = {
  knowledgeBases: [
    { id: "default", name: "Default", isDefault: true, reader: database("default", "Default", "# default body\n") },
    { id: "moying", name: "Moying", isDefault: false, reader: database("moying", "Moying", "# moying body\n") },
  ],
};

test("a catalog lists every database and routes each request to the one it names", async () => {
  const app = createApp({ kbRoot: "/nonexistent-kb", nativeTermReader: two });
  expect(await (await app.request("/api/knowledge-bases")).json()).toEqual({ knowledgeBases: [
    { id: "default", name: "Default", isDefault: true },
    { id: "moying", name: "Moying", isDefault: false },
  ] });
  expect(await (await app.request("/api/concepts/x/body?format=markdown&kb=moying")).text()).toBe("# moying body\n");
  // No `kb` means the configured default, not the first entry.
  expect(await (await app.request("/api/concepts/x/body?format=markdown")).text()).toBe("# default body\n");
  expect(await (await app.request("/api/concepts/x/body?format=markdown&kb=default")).text()).toBe("# default body\n");
});

test("an unserved id is a 404 and never falls back to another database", async () => {
  const app = createApp({ kbRoot: "/nonexistent-kb", nativeTermReader: two });
  for (const route of [
    "/api/concepts/x/body?format=markdown&kb=absent",
    "/api/meta?kb=absent",
    "/api/knowledge-bases?kb=absent",
  ]) {
    const response = await app.request(route);
    expect(response.status).toBe(404);
    expect(await response.text()).toContain("Unknown knowledge base");
  }
  const post = await app.request("/api/proposals?kb=absent", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "atom", conceptId: "x", proposedAtom: "a" }),
  });
  expect(post.status).toBe(404);
});

test("meta reports the selected database, not the first one", async () => {
  const app = createApp({ kbRoot: "/nonexistent-kb", nativeTermReader: two });
  expect(await (await app.request("/api/meta?kb=moying")).json()).toEqual({ kb: "moying", nodes: 0, edges: 0 });
  expect(await (await app.request("/api/meta")).json()).toEqual({ kb: "default", nodes: 0, edges: 0 });
});

test("an ambiguous catalog is refused instead of resolved by position", async () => {
  const ambiguous = [
    { ...two.knowledgeBases[0]!, isDefault: false },
    two.knowledgeBases[1]!,
  ];
  const app = createApp({ kbRoot: "/nonexistent-kb", nativeTermReader: { knowledgeBases: ambiguous } });
  const response = await app.request("/api/knowledge-bases");
  expect(response.status).toBe(400);
  expect(await response.text()).toContain("exactly one default knowledge base");

  const duplicated = { knowledgeBases: [two.knowledgeBases[0]!, { ...two.knowledgeBases[1]!, id: "default" }] };
  expect((await createApp({ kbRoot: "/nonexistent-kb", nativeTermReader: duplicated })
    .request("/api/knowledge-bases")).status).toBe(400);
});

test("health reports how many databases the gateway serves", async () => {
  const app = createApp({
    kbRoot: "/nonexistent-kb",
    nativeTermReader: two,
    nativeHealth: async () => ({
      ok: false,
      authority: "sage-db",
      mode: "rehearsal",
      databaseReady: true,
      databaseSourceIdentity: "ab".repeat(32),
      knowledgeBases: [],
    }),
  });
  const body = await (await app.request("/api/health")).json() as { kbCount: number };
  expect(body.kbCount).toBe(2);
});
