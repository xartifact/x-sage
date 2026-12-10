import { configuredScopeMode, type ScopeMode } from "@x-sage/service";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { isAbsolute } from "node:path";
import type { NativeCatalog, NativeTermReader } from "@x-sage/service";
import { readBuildInfo } from "./build-info.ts";
import { connectNativeCheckpointStore } from "./native-checkpoint-store.ts";
import { connectNativeDerivedArtifacts } from "./native-derived-artifacts.ts";
import { connectNativeFrontierDocument } from "./native-frontier-document.ts";
import { connectNativeTermReader } from "./native-term-reader.ts";

type NativeMode = "rehearsal" | "active";
type Capability = "read" | "write_aux" | "write_concept" | "propose" | "review";

export interface NativeHealth {
  ok: boolean;
  authority: "sage-db";
  mode: NativeMode;
  /** True only when every configured database answers at its expected identity. */
  databaseReady: boolean;
  /** Identity of the default database (the only one in a one-KB deployment). */
  databaseSourceIdentity: string;
  knowledgeBases: Array<{ id: string; databaseReady: boolean; databaseSourceIdentity: string }>;
}

export interface NativeStartup {
  catalog: NativeCatalog;
  health(): Promise<NativeHealth>;
}

/**
 * One configured database behind the gateway.
 *
 * The gateway routes by public id; everything below it is per-database, because
 * each sage-db process owns exactly one root and one credential set.
 */
interface DatabaseSpec {
  id: string;
  isDefault: boolean;
  defaultScopeMode?: ScopeMode | undefined;
  url: string;
  kbUuid: string;
  kbSlug: string;
  sourceIdentity: string;
  readTokenFile: string;
  auxTokenFile: string;
  conceptTokenFile: string;
  proposeTokenFile?: string;
  reviewTokenFile?: string;
  projectionDir: string;
}

interface Connected {
  id: string;
  isDefault: boolean;
  defaultScopeMode?: ScopeMode | undefined;
  name: string;
  reader: NativeTermReader;
  sourceIdentity: string;
  ready(): Promise<void>;
}

const MAX_PROBE_BODY = 16 * 1024;
const MAX_CATALOG_BYTES = 64 * 1024;

function required(env: NodeJS.ProcessEnv, key: string): string {
  const value = env[key];
  if (!value?.length) throw new Error(`Native database startup requires ${key}`);
  return value;
}

function readTokenFile(path: string, label: string): string {
  if (!isAbsolute(path)) throw new Error(`${label} must be absolute`);
  const token = readFileSync(path, "utf8").trim();
  if (!/^[0-9a-f]{64}$/.test(token)) throw new Error(`${label} contains an invalid credential`);
  return token;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : undefined;
}

async function probe(endpoint: URL, request?: RequestInit): Promise<Record<string, unknown>> {
  const response = await fetch(endpoint, {
    ...request,
    redirect: "error",
    signal: AbortSignal.timeout(4500),
  });
  const length = response.headers.get("content-length");
  if (!response.ok || length === null || !/^[0-9]+$/.test(length) || Number(length) > MAX_PROBE_BODY) {
    await response.body?.cancel();
    throw new Error("Native database startup probe refused");
  }
  const bytes = await response.arrayBuffer();
  if (bytes.byteLength !== Number(length)) throw new Error("Native database probe body does not match its length");
  const body = record(JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes)));
  if (!body) throw new Error("Native database probe returned a malformed object");
  return body;
}

/** Complete product coverage is checked against the assembled adapter, never an environment label. */
export function requireActiveCoverage(reader: NativeTermReader): void {
  const missing = [];
  if (!reader.frontier) missing.push("Frontier");
  if (!reader.checkpoints) missing.push("checkpoint");
  if (!reader.publishArtifacts) missing.push("projection");
  if (!reader.createConcept) missing.push("concept create");
  if (!reader.readCanonicalActivation) missing.push("canonical activation");
  if (!reader.readSemanticGraph) missing.push("semantic graph");
  if (!reader.readEdges) missing.push("edge projections");
  if (!reader.readGraphSnapshot) missing.push("graph reads");

  if (!reader.readProposalFiles) missing.push("proposal list/detail");
  if (typeof reader.submitProposal?.edge !== "function" ||
      typeof reader.submitProposal.atom !== "function" ||
      typeof reader.submitProposal.body !== "function") missing.push("proposal submission");
  if (typeof reader.proposalMerge?.list !== "function" ||
      typeof reader.proposalMerge.decide !== "function") missing.push("proposal merge");
  if (missing.length > 0) throw new Error(`Native database activation refused, missing ${missing.join(", ")}`);
}

function field(entry: Record<string, unknown>, key: string, label: string): string {
  const value = entry[key];
  if (typeof value !== "string" || value === "") {
    throw new Error(`Native catalog entry ${label} requires ${key}`);
  }
  return value;
}

function optionalField(entry: Record<string, unknown>, key: string, label: string): string | undefined {
  const value = entry[key];
  if (value === undefined) return undefined;
  if (typeof value !== "string" || value === "") {
    throw new Error(`Native catalog entry ${label} has an invalid ${key}`);
  }
  return value;
}

/**
 * Read the operator's catalog file, or derive the single database from the flat
 * environment.
 *
 * Both shapes produce the same list, so the connector below has exactly one
 * code path and a one-KB deployment keeps its existing configuration.
 * `X_SAGE_DB_CATALOG` is rendered empty by Compose when no catalog is mounted,
 * so an empty value means the flat shape rather than an error.
 */
function loadSpecs(env: NodeJS.ProcessEnv): DatabaseSpec[] {
  const catalogPath = env.X_SAGE_DB_CATALOG || undefined;
  if (catalogPath === undefined) return [flatSpec(env)];
  if (!isAbsolute(catalogPath)) throw new Error("X_SAGE_DB_CATALOG must be absolute");
  const bytes = readFileSync(catalogPath);
  if (bytes.byteLength > MAX_CATALOG_BYTES) throw new Error("Native catalog file exceeds its byte limit");
  const document = record(JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes)));
  if (document?.version !== "1" || !Array.isArray(document.knowledgeBases) || document.knowledgeBases.length === 0) {
    throw new Error("Native catalog requires version 1 and at least one knowledge base");
  }
  return document.knowledgeBases.map((raw, index) => {
    const entry = record(raw);
    const label = `#${index + 1}`;
    if (!entry) throw new Error(`Native catalog entry ${label} is not an object`);
    const id = field(entry, "id", label);
    if (!/^[a-z0-9][a-z0-9-]*$/.test(id)) throw new Error(`Native catalog entry ${label} has an invalid id`);
    if (typeof entry.isDefault !== "boolean") throw new Error(`Native catalog entry ${label} requires isDefault`);
    const proposeTokenFile = optionalField(entry, "proposeTokenFile", label);
    const reviewTokenFile = optionalField(entry, "reviewTokenFile", label);
    return {
      id,
      isDefault: entry.isDefault,
      defaultScopeMode: configuredScopeMode(entry.defaultScopeMode),
      url: field(entry, "url", label),
      kbUuid: field(entry, "kbUuid", label),
      kbSlug: field(entry, "kbSlug", label),
      sourceIdentity: field(entry, "sourceIdentity", label),
      readTokenFile: field(entry, "readTokenFile", label),
      auxTokenFile: field(entry, "auxTokenFile", label),
      conceptTokenFile: field(entry, "conceptTokenFile", label),
      ...(proposeTokenFile === undefined ? {} : { proposeTokenFile }),
      ...(reviewTokenFile === undefined ? {} : { reviewTokenFile }),
      projectionDir: field(entry, "projectionDir", label),
    } satisfies DatabaseSpec;
  });
}

/** The one-KB deployment shape: every database binding comes from its own variable. */
function flatSpec(env: NodeJS.ProcessEnv): DatabaseSpec {
  const proposeTokenFile = env.X_SAGE_DB_PROPOSE_TOKEN_FILE;
  const reviewTokenFile = env.X_SAGE_DB_REVIEW_TOKEN_FILE;
  return {
    id: required(env, "X_SAGE_DB_KB_SLUG"),
    isDefault: true,
    defaultScopeMode: configuredScopeMode(env.X_SAGE_DB_DEFAULT_SCOPE_MODE),
    url: required(env, "X_SAGE_DB_URL"),
    kbUuid: required(env, "X_SAGE_DB_KB_UUID"),
    kbSlug: required(env, "X_SAGE_DB_KB_SLUG"),
    sourceIdentity: required(env, "X_SAGE_DB_SOURCE_IDENTITY"),
    readTokenFile: required(env, "X_SAGE_DB_READ_TOKEN_FILE"),
    auxTokenFile: required(env, "X_SAGE_DB_AUX_TOKEN_FILE"),
    conceptTokenFile: required(env, "X_SAGE_DB_CONCEPT_TOKEN_FILE"),
    ...(proposeTokenFile === undefined ? {} : { proposeTokenFile }),
    ...(reviewTokenFile === undefined ? {} : { reviewTokenFile }),
    projectionDir: required(env, "X_SAGE_DB_PROJECTION_DIR"),
  };
}

/** Refuse a catalog whose ids cannot be resolved without guessing. */
function checkSpecs(specs: readonly DatabaseSpec[]): void {
  if (new Set(specs.map((spec) => spec.id)).size !== specs.length) {
    throw new Error("Native catalog repeats a knowledge base id");
  }
  if (new Set(specs.map((spec) => spec.kbSlug)).size !== specs.length) {
    throw new Error("Native catalog repeats a knowledge base slug");
  }
  if (specs.filter((spec) => spec.isDefault).length !== 1) {
    throw new Error("Native catalog requires exactly one default knowledge base");
  }
}

async function handshake(
  spec: DatabaseSpec,
  target: URL,
  token: string,
  expectedCapability: Capability,
): Promise<void> {
  const body = await probe(new URL("/sage.v1.SageCommandService/Handshake", target), {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify({
      envelope: {
        protocolVersion: 1, kbUuid: spec.kbUuid, requestId: randomUUID(), deadlineMs: 4000, readSet: [],
      },
    }),
  });
  if (body.sourceIdentity !== spec.sourceIdentity || !Array.isArray(body.capabilities) ||
      body.capabilities.length !== 1 || body.capabilities[0] !== expectedCapability) {
    throw new Error(`Native database ${spec.id} identity or scoped credential capability disagrees`);
  }
}

/**
 * Assemble the Bun product over every explicitly configured loopback database.
 *
 * Credentials are per database and none may repeat across databases: a token
 * that reads two stores is not scoped, and the gateway would report isolation
 * it does not have.
 */
export async function connectNativeStartup(
  env: NodeJS.ProcessEnv,
  hostname: string,
  publicWriteToken: string | undefined,
): Promise<NativeStartup | undefined> {
  const mode = env.X_SAGE_DB_MODE;
  if (mode === undefined && !Object.keys(env).some((name) => name.startsWith("X_SAGE_DB_"))) return undefined;
  if (mode !== "rehearsal" && mode !== "active") {
    throw new Error("Native database startup requires explicit rehearsal or active mode");
  }
  if (mode === "rehearsal" && !["127.0.0.1", "::1"].includes(hostname)) {
    throw new Error("Native database rehearsal requires a public listener on loopback");
  }
  if (!publicWriteToken) throw new Error("Native database mode requires the Bun public write token");
  const specs = loadSpecs(env);
  checkSpecs(specs);

  const owners = new Map<string, string>();
  const claim = (token: string, owner: string): void => {
    const previous = owners.get(token);
    if (previous !== undefined) {
      throw new Error(`${owner} repeats the credential of ${previous}; the public and private database roles require distinct credentials`);
    }
    owners.set(token, owner);
  };
  claim(publicWriteToken, "the public write token");
  const verifyCatalogs: Array<() => Promise<void>> = [];

  const connected: Connected[] = [];
  for (const spec of specs) {
    if (!/^[0-9a-f]{64}$/.test(spec.sourceIdentity)) {
      throw new Error(`Native database source identity for ${spec.id} must be lowercase SHA-256`);
    }
    const read = readTokenFile(spec.readTokenFile, `${spec.id} X_SAGE_DB_READ_TOKEN_FILE`);
    const aux = readTokenFile(spec.auxTokenFile, `${spec.id} X_SAGE_DB_AUX_TOKEN_FILE`);
    const concept = readTokenFile(spec.conceptTokenFile, `${spec.id} X_SAGE_DB_CONCEPT_TOKEN_FILE`);
    const proposalFiles = [spec.proposeTokenFile, spec.reviewTokenFile];
    const proposalCredentials = proposalFiles.some(Boolean) ? {
      proposalProposeToken: readTokenFile(spec.proposeTokenFile!, `${spec.id} X_SAGE_DB_PROPOSE_TOKEN_FILE`),
      proposalReviewToken: readTokenFile(spec.reviewTokenFile!, `${spec.id} X_SAGE_DB_REVIEW_TOKEN_FILE`),
    } : undefined;
    const roles: Array<[string, Capability]> = [[read, "read"], [aux, "write_aux"], [concept, "write_concept"]];
    if (proposalCredentials) {
      roles.push([proposalCredentials.proposalProposeToken, "propose"],
        [proposalCredentials.proposalReviewToken, "review"]);
    }
    for (const [token, capability] of roles) claim(token, `the ${capability} credential for ${spec.id}`);

    const reader = {
      ...connectNativeTermReader({
        url: spec.url, kbUuid: spec.kbUuid, kbSlug: spec.kbSlug, token: read,
        writeConceptToken: concept, ...proposalCredentials,
      }),
      frontier: connectNativeFrontierDocument({ url: spec.url, kbUuid: spec.kbUuid, readToken: read, writeToken: aux }),
      checkpoints: connectNativeCheckpointStore({ url: spec.url, kbUuid: spec.kbUuid, readToken: read, writeToken: aux }),
      publishArtifacts: connectNativeDerivedArtifacts(spec.projectionDir),
    };
    const target = new URL(spec.url);
    connected.push({
      id: spec.id,
      isDefault: spec.isDefault,
      defaultScopeMode: spec.defaultScopeMode,
      name: spec.kbSlug,
      reader,
      sourceIdentity: spec.sourceIdentity,
      async ready() {
        const health = await probe(new URL("/api/health", target));
        if (health.engine !== "sage-db" || health.ok !== true || health.readReady !== true ||
            health.writeReady !== true || health.sourceIdentity !== spec.sourceIdentity) {
          throw new Error(`Native database ${spec.id} is not Ready at the expected source identity`);
        }
        await Promise.all(roles.map(([token, capability]) => handshake(spec, target, token, capability)));
      },
    });
    verifyCatalogs.push(async () => {
      // The Rust process names the one KB it owns; the catalog must agree or the
      // gateway would advertise a slug the database does not serve.
      const catalog = await probe(new URL("/api/knowledge-bases", target), {
        headers: { authorization: `Bearer ${read}` },
      });
      const entry = Array.isArray(catalog.knowledgeBases) && catalog.knowledgeBases.length === 1
        ? record(catalog.knowledgeBases[0])
        : undefined;
      if (entry?.id !== spec.kbSlug || entry.isDefault !== true || typeof entry.name !== "string") {
        throw new Error(`Native database startup found a different KB catalog at ${spec.id}`);
      }
      const named = connected.find(({ id }) => id === spec.id);
      if (named) named.name = entry.name;
    });
  }

  if (mode === "active") {
    for (const { reader } of connected) requireActiveCoverage(reader);
    if (specs.some((spec) => spec.proposeTokenFile === undefined || spec.reviewTokenFile === undefined)) {
      throw new Error("Native database activation requires proposal credentials");
    }
    const build = readBuildInfo(env);
    if (build.commitHash === "unknown" || build.buildRef === "unknown" ||
        build.commitHash !== required(env, "X_SAGE_DB_EXPECTED_BUN_COMMIT") ||
        build.buildRef !== required(env, "X_SAGE_DB_EXPECTED_BUN_REF")) {
      throw new Error("Native database mode requires the intended deployed Bun build");
    }
  }

  await Promise.all(verifyCatalogs.map((verify) => verify()));
  await Promise.all(connected.map(({ ready }) => ready()));

  const catalog: NativeCatalog = {
    knowledgeBases: connected.map(({ id, isDefault, name, reader, defaultScopeMode }) => ({ id, isDefault, name, reader, defaultScopeMode })),
  };
  const fallback = connected.find(({ isDefault }) => isDefault)!;

  return {
    catalog,
    async health() {
      const knowledgeBases = await Promise.all(connected.map(async ({ id, sourceIdentity, ready }) => {
        let databaseReady = false;
        try {
          await ready();
          databaseReady = true;
        } catch {
          // A failed lookup is observable as an unhealthy Bun service.
        }
        return { id, databaseReady, databaseSourceIdentity: sourceIdentity };
      }));
      const databaseReady = knowledgeBases.every((entry) => entry.databaseReady);
      return {
        ok: mode === "active" && databaseReady,
        authority: "sage-db",
        mode,
        databaseReady,
        databaseSourceIdentity: fallback.sourceIdentity,
        knowledgeBases,
      };
    },
  };
}
