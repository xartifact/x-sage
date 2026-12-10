import { Hono } from "hono";
import { cors } from "hono/cors";
import { compress } from "hono/compress";
import { timingSafeEqual } from "node:crypto";
import { bodyLimit } from "hono/body-limit";
import { handleRequest, nativeKnowledgeBases, type ApiMethod, type ApiRequest, type NativeSource } from "@x-sage/service";
import { kb, type KbContext, wantsText } from "@x-sage/service";
import { readBuildInfo } from "./build-info.ts";
import type { NativeHealth } from "./native-startup.ts";

export interface AppOptions {
  /** Absolute path to the KB directory. */
  kbRoot: string;
  registryPath?: string | undefined;
  /**
   * Native database integration: one reader, or a catalog of readers keyed by
   * the KB id clients select. Unwired operations are refused.
   */
  nativeTermReader?: NativeSource;
  nativeHealth?: () => Promise<NativeHealth>;
  /** Origin allowed to call the API; defaults to any, which suits local dev. */
  corsOrigin?: string;
  /**
   * Token required for every write (non-GET) request. Unset means writes are
   * open — acceptable only when the server is bound to loopback.
   */
  writeToken?: string;
}

/** Methods that mutate the KB. These require a token when one is configured. */
const WRITE_METHODS: Record<string, true> = { POST: true, PUT: true, DELETE: true, PATCH: true };

const isWrite = (method: string): boolean => WRITE_METHODS[method] === true;

/**
 * HTTP adapter over the shared dispatcher.
 *
 * There is no route table here on purpose: `handleRequest` in `@x-sage/service`
 * owns routing, validation and rendering, so the CLI and this server cannot
 * drift. This layer only does transport work — parse the request, apply
 * auth/CORS/limits, convert the dispatcher's `{status, contentType, body}` into
 * a Response.
 */
export function createApp(options: AppOptions) {
  const ctx: KbContext = { ...kb(options.kbRoot), ...(options.registryPath ? { registryPath: options.registryPath } : {}) };
  const app = new Hono();

  app.use("*", cors({ origin: options.corsOrigin ?? "*", exposeHeaders: ["ETag", "X-Sage-Scope", "X-Sage-Scope-Mode"] }));

  // The viz payload is ~93 KB of JSON and every response is generated per
  // request, so compression is the difference between usable and not over a
  // remote link.
  app.use("*", compress());

  app.use("/api/*", bodyLimit({
    maxSize: 256 * 1024,
    onError: (c) => c.json({ error: "Request body too large" }, 413),
  }));

  if (options.writeToken !== undefined) {
    const token = options.writeToken;
    app.use("/api/*", async (c, next) => {
      if (!isWrite(c.req.method)) return next();

      const header = c.req.header("authorization") ?? "";
      const presented = header.startsWith("Bearer ") ? header.slice("Bearer ".length) : "";

      // Compare lengths first so `timingSafeEqual` cannot throw on a size
      // mismatch, then compare in constant time: a token check that leaks
      // prefix length is worth brute-forcing over a slow link.
      const expected = new TextEncoder().encode(token);
      const actual = new TextEncoder().encode(presented);
      const sameLength = expected.length === actual.length;
      const equal = sameLength && timingSafeEqual(expected, actual);

      if (!equal) {
        // The middleware runs before the dispatcher, so it must honour the
        // requested format itself: a CLI asking for text would otherwise print
        // a JSON object where a sentence belongs.
        const message = "Unauthorized: a Bearer token is required for write requests";
        const url = new URL(c.req.url);
        return wantsText(url.searchParams.get("format"), c.req.header("accept"))
          ? c.text(`${message}\n`, 401)
          : c.json({ error: message }, 401);
      }
      return next();
    });
  }

  app.get("/api/health", async (c) => {
    if (!options.nativeHealth) {
      if (options.nativeTermReader) {
        return c.json({ ok: false, authority: "sage-db", mode: "unverified", ...readBuildInfo() }, 503);
      }
      const report = await handleRequest(ctx, { method: "GET", path: "/health", query: { format: "json" } });
      const body = JSON.parse(report.body);
      return c.json({ ok: report.status === 200, ...body, ...readBuildInfo() }, report.status === 200 ? 200 : 503);
    }
    const native = await options.nativeHealth();
    const source = options.nativeTermReader;
    const kbCount = source === undefined ? {} : { kbCount: nativeKnowledgeBases(source).length };
    return c.json({ ...native, ...kbCount, kb: options.kbRoot, ...readBuildInfo() }, native.ok ? 200 : 503);
  });

  // Every other /api route goes through the dispatcher. Registering one handler
  // for the whole prefix keeps the routing table in exactly one place.
  app.all("/api/*", async (c) => {
    const url = new URL(c.req.url);
    const path = url.pathname.slice("/api".length);

    let body: unknown;
    if (isWrite(c.req.method)) {
      // A body is optional for endpoints whose arguments are all in the path.
      // A body that is present but malformed is NOT absent: dropping it let a
      // truncated payload fall through to defaults (an omitted `file` means
      // "merge everything").
      const raw = await c.req.text();
      if (raw.trim() !== "") {
        try {
          body = JSON.parse(raw);
        } catch {
          return c.json({ error: "Request body is not valid JSON" }, 400);
        }
      }
    }

    for (const name of ["scope", "scopeMode", "scopeFields"]) {
      if (url.searchParams.getAll(name).length > 1) return c.json({ error: `Duplicate query parameter: ${name}` }, 400);
    }
    const query: Record<string, string | undefined> = {};
    url.searchParams.forEach((value, key) => {
      query[key] = value;
    });
    const ifNoneMatch = c.req.header("if-none-match");

    const request: ApiRequest = {
      method: c.req.method as ApiMethod,
      path,
      query,
      ...(body === undefined ? {} : { body }),
      ...(ifNoneMatch === undefined ? {} : { headers: { "if-none-match": ifNoneMatch } }),
    };

    const response = await handleRequest(ctx, request, c.req.header("accept"), options.nativeTermReader);
    // `304` carries no body, and the dispatcher's validators are the only headers
    // this layer adds: everything else is Content-Type for the body it describes.
    if (response.status === 304) {
      return new Response(null, {
        status: 304,
        ...(response.headers === undefined ? {} : { headers: response.headers }),
      });
    }
    return new Response(response.body, {
      status: response.status,
      headers: {
        "content-type": response.contentType,
        ...response.headers,
      },
    });
  });

  return app;
}
