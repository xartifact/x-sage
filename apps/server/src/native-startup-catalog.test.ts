import { expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { connectNativeStartup } from "./native-startup.ts";

const SHA = "ab".repeat(32);
const KB = "77".repeat(16);

function json(body: unknown) {
  const data = JSON.stringify(body);
  return new Response(data, {
    headers: {
      "content-length": String(Buffer.byteLength(data)),
      "content-type": "application/json",
    },
  });
}

/**
 * A loopback stand-in for one sage-db process: health, one-KB catalog and a
 * Handshake that honours the exact token set it was given.
 */
function database(options: { slug: string; name: string; tokens: Map<string, string> }) {
  return Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const route = new URL(request.url).pathname;
      if (route === "/api/health") {
        return json({ engine: "sage-db", sourceIdentity: SHA, ok: true, readReady: true, writeReady: true });
      }
      const token = request.headers.get("authorization")?.replace("Bearer ", "");
      const capability = token === undefined ? undefined : options.tokens.get(token);
      if (capability === undefined) return new Response(null, { status: 401 });
      if (route === "/api/knowledge-bases") {
        return json({ knowledgeBases: [{ id: options.slug, name: options.name, isDefault: true }] });
      }
      return json({ sourceIdentity: SHA, capabilities: [capability] });
    },
  });
}

test("a catalog file connects every database and aggregates readiness", async () => {
  const directory = await mkdtemp(join(tmpdir(), "sage-native-catalog-"));
  try {
    const read = "12".repeat(32);
    const aux = "34".repeat(32);
    const concept = "56".repeat(32);
    const secondRead = "9a".repeat(32);
    const secondAux = "9b".repeat(32);
    const secondConcept = "9c".repeat(32);
    const first = database({
      slug: "default",
      name: "Default",
      tokens: new Map([[read, "read"], [aux, "write_aux"], [concept, "write_concept"]]),
    });
    const second = database({
      slug: "moying",
      name: "Moying",
      tokens: new Map([[secondRead, "read"], [secondAux, "write_aux"], [secondConcept, "write_concept"]]),
    });

    const credentialFiles = async (name: string, values: string[]) => {
      const paths: string[] = [];
      for (const [index, value] of values.entries()) {
        const path = join(directory, `${name}-${index}.token`);
        await writeFile(path, value);
        paths.push(path);
      }
      return paths;
    };
    const [firstRead, firstAux, firstConcept] = await credentialFiles("first", [read, aux, concept]);
    const [secondReadFile, secondAuxFile, secondConceptFile] =
      await credentialFiles("second", [secondRead, secondAux, secondConcept]);
    const catalogPath = join(directory, "catalog.json");
    const entries = [
      {
        id: "default", isDefault: true, defaultScopeMode: "exact", url: first.url.href, kbUuid: KB, kbSlug: "default",
        sourceIdentity: SHA, readTokenFile: firstRead, auxTokenFile: firstAux,
        conceptTokenFile: firstConcept, projectionDir: join(directory, "projection-default"),
      },
      {
        id: "moying", isDefault: false, defaultScopeMode: "subtree", url: second.url.href, kbUuid: KB, kbSlug: "moying",
        sourceIdentity: SHA, readTokenFile: secondReadFile, auxTokenFile: secondAuxFile,
        conceptTokenFile: secondConceptFile, projectionDir: join(directory, "projection-moying"),
      },
    ];
    const env = {
      X_SAGE_DB_MODE: "rehearsal",
      X_SAGE_DB_CATALOG: catalogPath,
      X_SAGE_DB_PROJECTION_DIR: join(directory, "unused"),
    };
    await writeFile(catalogPath, JSON.stringify({ version: "1", knowledgeBases: entries }));

    const startup = (await connectNativeStartup(env, "127.0.0.1", "public"))!;
    expect(startup.catalog.knowledgeBases.map(({ id, name, isDefault }) => ({ id, name, isDefault })))
      .toEqual([
        { id: "default", name: "Default", isDefault: true },
        { id: "moying", name: "Moying", isDefault: false },
      ]);
    expect(startup.catalog.knowledgeBases.map(entry => entry.defaultScopeMode)).toEqual(["exact", "subtree"]);
    expect((startup.catalog.knowledgeBases[1]!.reader as { kbSlug: string }).kbSlug).toBe("moying");
    expect(await startup.health()).toMatchObject({
      mode: "rehearsal",
      databaseReady: true,
      databaseSourceIdentity: SHA,
      knowledgeBases: [
        { id: "default", databaseReady: true, databaseSourceIdentity: SHA },
        { id: "moying", databaseReady: true, databaseSourceIdentity: SHA },
      ],
    });

    // One process failing must not report the gateway ready: operators read one flag.
    await second.stop(true);
    expect(await startup.health()).toMatchObject({
      databaseReady: false,
      knowledgeBases: [
        { id: "default", databaseReady: true },
        { id: "moying", databaseReady: false },
      ],
    });
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("ambiguous or shared credentials are refused before any request is served", async () => {
  const directory = await mkdtemp(join(tmpdir(), "sage-native-catalog-refused-"));
  try {
    const token = "12".repeat(32);
    const write = join(directory, "token");
    await writeFile(write, token);
    const entry = (id: string, isDefault: boolean) => ({
      id, isDefault, url: "http://127.0.0.1:3901", kbUuid: KB, kbSlug: id,
      sourceIdentity: SHA, readTokenFile: write, auxTokenFile: write,
      conceptTokenFile: write, projectionDir: directory,
    });
    const catalogPath = join(directory, "catalog.json");
    const run = async (knowledgeBases: unknown[]) => {
      await writeFile(catalogPath, JSON.stringify({ version: "1", knowledgeBases }));
      return connectNativeStartup({ X_SAGE_DB_MODE: "rehearsal", X_SAGE_DB_CATALOG: catalogPath }, "127.0.0.1", "public");
    };

    await expect(run([entry("default", false), entry("moying", false)]))
      .rejects.toThrow("exactly one default knowledge base");
    await expect(run([entry("default", true), { ...entry("moying", false), id: "default" }]))
      .rejects.toThrow("repeats a knowledge base id");
    // Two databases cannot share a credential: it is not scoped to one store.
    await expect(run([entry("default", true), { ...entry("moying", false), readTokenFile: write }]))
      .rejects.toThrow("repeats the credential");
    await expect(run([{ ...entry("default", true), defaultScopeMode: "typo" }]))
      .rejects.toThrow("Invalid defaultScopeMode");
    await expect(run([{ ...entry("default", true), isDefault: "yes" }]))
      .rejects.toThrow("requires isDefault");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
