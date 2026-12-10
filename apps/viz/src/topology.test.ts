import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { fetchConceptBody, fetchTopology, searchConcepts } from "./api";
import { createTopologyPoll } from "./useGraphData";
import type { GraphData } from "./types";

const origin = "https://viz.example";
const windowDescriptor = Object.getOwnPropertyDescriptor(globalThis, "window");
beforeEach(() => {
  Object.defineProperty(globalThis, "window", { configurable: true, value: { location: { origin } } });
});
afterEach(() => {
  mock.restore();
  if (windowDescriptor) Object.defineProperty(globalThis, "window", windowDescriptor);
  else Reflect.deleteProperty(globalThis, "window");
});

function proof(scope: string, mode: string) {
  return { "X-Sage-Scope": scope, "X-Sage-Scope-Mode": mode };
}

function interceptRequests() {
  const requests: { url: URL; headers: Headers; signal: AbortSignal; respond: (res: Response) => void }[] = [];
  const intercept = (...[input, init]: Parameters<typeof fetch>) => {
    const reply = Promise.withResolvers<Response>();
    requests.push({
      url: new URL(String(input)), headers: new Headers(init?.headers), signal: init!.signal!,
      respond: reply.resolve,
    });
    return reply.promise;
  };
  spyOn(globalThis, "fetch").mockImplementation(Object.assign(intercept, { preconnect: fetch.preconnect }));
  return requests;
}

const topology: GraphData = {
  nodes: [{
    id: "one", atom: "summary", layer: 1, domain: [], triggers: [],
    confidence: "confirmed", source: "domain", filePath: "",
  }],
  edges: [],
};
const graphResponse = (etag: string) => Response.json(topology, { headers: { ETag: etag } });
type GraphState = Parameters<Parameters<typeof createTopologyPoll>[2]>[0];

test("first load and every poll request only topology; equal validators preserve the graph and body version", async () => {
  const requests = interceptRequests();
  const states: GraphState[] = [];
  const poll = createTopologyPoll("团队 A", "reader", (state) => states.push(state));
  for (const response of [graphResponse('W/"1"'), new Response(null, { status: 304 }), graphResponse('W/"1"'), graphResponse('W/"2"')]) {
    const read = poll.refresh();
    requests.at(-1)!.respond(response);
    await read;
  }
  expect(requests).toHaveLength(4);
  for (const { url, headers } of requests) {
    expect(url.pathname).toBe("/api/viz");
    expect(url.searchParams.get("view")).toBe("topology");
    expect(url.searchParams.get("kb")).toBe("团队 A");
    expect(headers.get("Authorization")).toBe("Bearer reader");
  }
  expect(requests.map(({ headers }) => headers.get("If-None-Match"))).toEqual([null, 'W/"1"', 'W/"1"', 'W/"1"']);
  expect(states.map(({ version }) => version)).toEqual([1, 1, 1, 2]);
  expect(states[1]!.data).toBe(states[0]!.data);
  expect(states[2]!.data).toBe(states[0]!.data);
  expect(states[3]!.data).toEqual(topology);
  expect(states[3]!.data).not.toBe(states[0]!.data);
});

test("superseded polls, including late failures, cannot publish into a refreshed or closed workspace", async () => {
  const requests = interceptRequests();
  const states: GraphState[] = [];
  const poll = createTopologyPoll("alpha", "", (state) => states.push(state));
  const slow = poll.refresh();
  await poll.refresh();
  expect(requests).toHaveLength(1);
  const latest = poll.refresh(true);
  expect(requests[0]!.signal.aborted).toBe(true);
  requests[1]!.respond(graphResponse('"new"'));
  await latest;
  requests[0]!.respond(new Response(null, { status: 403 }));
  await slow;
  const last = poll.refresh();
  expect(requests[2]!.headers.get("If-None-Match")).toBe('"new"');
  poll.cancel();
  expect(requests[2]!.signal.aborted).toBe(true);
  requests[2]!.respond(graphResponse('"late"'));
  await last;
  expect(states).toHaveLength(1);
  expect(states[0]!.error).toBeNull();
});

test("a transient failure keeps the last validator; revoked access clears the snapshot", async () => {
  const requests = interceptRequests();
  const states: GraphState[] = [];
  const poll = createTopologyPoll("alpha", "reader", (state) => states.push(state));
  for (const response of [graphResponse('"a"'), new Response(null, { status: 503 }), new Response(null, { status: 403 }), graphResponse('"b"')]) {
    const read = poll.refresh();
    requests.at(-1)!.respond(response);
    await read;
  }
  expect(states[1]!.error).toContain("503");
  expect(states[1]!.data).toBe(states[0]!.data);
  expect(states[2]!.data).toBeNull();
  expect(states[2]!.error).toContain("403");
  expect(requests.map(({ headers }) => headers.get("If-None-Match"))).toEqual([null, '"a"', '"a"', null]);
  expect(states[3]!.error).toBeNull();
});

test("an initial 304 cannot supply a graph", async () => {
  const requests = interceptRequests();
  const read = fetchTopology("other", "new-reader", null, new AbortController().signal);
  requests[0]!.respond(new Response(null, { status: 304 }));
  await expect(read).rejects.toThrow("图谱缺少可复用的版本");
});

test("body reads use the selected slug, KB, token and signal and reject another concept's prose", async () => {
  const requests = interceptRequests();
  const slug = "概念#1";
  const { signal } = new AbortController();
  const read = () => fetchConceptBody("团队 A", slug, "reader", signal);
  const success = read();
  const request = requests[0]!;
  expect(request.url.pathname).toBe(`/api/concepts/${encodeURIComponent(slug)}/body`);
  expect(request.url.searchParams.get("kb")).toBe("团队 A");
  expect(request.headers.get("Authorization")).toBe("Bearer reader");
  expect(request.signal).toBe(signal);
  request.respond(Response.json({ conceptId: slug, body: "# One" }));
  expect(await success).toBe("# One");
  for (const invalid of [{ conceptId: "other", body: "# Other" }, { conceptId: slug }]) {
    const result = read();
    requests.at(-1)!.respond(Response.json(invalid));
    await expect(result).rejects.toThrow("概念正文响应无效");
  }
});

test("scope changes start a fresh validator chain and late old results cannot publish", async () => {
  const requests = interceptRequests();
  const states: GraphState[] = [];
  const publish = (state: GraphState) => states.push(state);
  const first = createTopologyPoll("demo", "reader", publish, { path: "science", mode: "default" });
  const scoped = (mode: string) => Response.json({ ...topology, scope: "science", scopeMode: mode, nodes: [], publication: "v1" }, { headers: { ETag: mode, ...proof("science", mode) } });
  const initial = first.refresh();
  expect(requests[0]!.url.searchParams.get("scope")).toBe("science");
  expect(requests[0]!.url.searchParams.has("scopeMode")).toBe(false);
  requests[0]!.respond(scoped("subtree"));
  await initial;
  const delayed = first.refresh();
  expect(requests[1]!.headers.get("If-None-Match")).toBe("subtree");
  first.cancel();
  const exact = createTopologyPoll("demo", "reader", publish, { path: "science", mode: "exact" });
  const current = exact.refresh();
  expect(requests[2]!.url.searchParams.get("scopeMode")).toBe("exact");
  expect(requests[2]!.headers.has("If-None-Match")).toBe(false);
  requests[2]!.respond(scoped("exact"));
  await current;
  requests[1]!.respond(new Response(null, { status: 304 }));
  await delayed;
  expect(states.map(state => state.data?.scopeMode)).toEqual(["subtree", "exact"]);
});

test("scoped search preserves server rank and fails closed on a mismatched response", async () => {
  const requests = interceptRequests();
  const selection = { path: "science.physics", mode: "default" } as const;
  const read = () => searchConcepts("sample", "reader", "模型 & terms", selection, { edges: [], nodes: ["z", "a"].map(id => ({...topology.nodes[0]!, id, scope: selection.path})), scopeMode: "exact", publication: "v1" }, new AbortController().signal);
  for (const scope of ["science.physics", "science"]) {
    const pending = read();
    const request = requests.at(-1)!;
    expect(request.url.pathname).toBe("/api/search");
    expect(Object.fromEntries(request.url.searchParams)).toEqual({
      q: "模型 & terms", scopeFields: "true", scope: "science.physics", format: "json", kb: "sample",
    });
    request.respond(Response.json({ scope, scopeMode: "exact", publication: "v1", results: ["z", "a"].map(id => ({id, scope})) }, {headers: proof(selection.path, "exact")}));
    if (scope === selection.path) expect(await pending).toEqual(["z", "a"]);
    else await expect(pending).rejects.toThrow("范围与请求不符");
  }
});

test("opening a subtree match uses that node's exact path for the body", async () => {
  const requests = interceptRequests();
  const read = fetchConceptBody("sample", "child", "", new AbortController().signal, "science.physics");
  expect(requests[0]!.url.searchParams.get("scope")).toBe("science.physics");
  expect(requests[0]!.url.searchParams.has("scopeMode")).toBe(false);
  requests[0]!.respond(Response.json({ conceptId: "child", body: "body", frontmatter: { scope: "science.physics" } }, {headers: proof("science.physics", "exact")}));
  expect(await read).toBe("body");
});

test("whole-KB keywords request public search without range parameters and retain server order", async () => {
  const requests = interceptRequests();
  const read = searchConcepts("demo", "reader", "模型", { path: "", mode: "default" }, {edges: [], nodes: ["qa-a", "qa-b"].map(id => ({...topology.nodes[0]!, id}))}, new AbortController().signal);
  const request = requests[0]!;
  expect(request.url.pathname).toBe("/api/search");
  expect(Object.fromEntries(request.url.searchParams)).toEqual({ q: "模型", format: "json", kb: "demo", scopeFields: "true" });
  request.respond(Response.json({ keyword: "模型", results: [{ id: "qa-b" }, { id: "qa-a" }] }));
  expect(await read).toEqual(["qa-b", "qa-a"]);
});

test("scoped bodies reject a matching slug without confirmation of the selected node's exact path", async () => {
  const requests = interceptRequests();
  const path = "science.physics";
  for (const [scope, header] of [[undefined, path], ["science", path], [path, undefined]]) {
    const read = fetchConceptBody("demo", "child", "", new AbortController().signal, path);
    requests.at(-1)!.respond(Response.json({ conceptId: "child", body: "old body", frontmatter: {scope} },
      { headers: header ? proof(header, "exact") : {} }));
    await expect(read).rejects.toThrow("范围");
  }
});

test("scoped search with the same hit ID on a later publication cannot join the older atom", async () => {
  const requests = interceptRequests();
  const selection = {path: "science", mode: "subtree"} as const;
  const graph: GraphData = {nodes: [{...topology.nodes[0]!, scope: "science.physics"}], edges: [],
    scope: "science", scopeMode: "subtree", publication: "before"};
  for (const publication of ["after", "before"]) {
    const read = searchConcepts("demo", "reader", "model", selection, graph, new AbortController().signal);
    requests.at(-1)!.respond(Response.json({ scope: "science", scopeMode: "subtree", publication,
      results: [{ id: "one", scope: "science.physics" }] }, { headers: proof("science", "subtree") }));
    if (publication === "after") await expect(read).rejects.toThrow("版本不一致");
    else expect(await read).toEqual(["one"]);
  }
});

test("a stale peer returning a 304 without selection proof invalidates the scoped snapshot", async () => {
  const requests = interceptRequests();
  const states: GraphState[] = [];
  const scope = "science";
  const poll = createTopologyPoll("demo", "", state => states.push(state), { path: scope, mode: "default" });
  const read = poll.refresh();
  requests[0]!.respond(Response.json({ nodes: [], edges: [], scope, scopeMode: "exact", publication: "v1" },
    { headers: { ETag: "v1", ...proof(scope, "exact") } }));
  await read;
  const next = poll.refresh();
  requests[1]!.respond(new Response(null, { status: 304 }));
  await next;
  expect(states[1]!.data).toBeNull();
  expect(states[1]!.error).toContain("范围");
});

test("a stale topology cannot expose an unassigned or sibling path as a subtree selection", async () => {
  const requests = interceptRequests();
  const selection = { path: "science", mode: "subtree" } as const;
  for (const scope of [undefined, "science-fiction"]) {
    const read = fetchTopology("kb", "", null, new AbortController().signal, selection);
    requests.at(-1)!.respond(Response.json({ ...topology, nodes: [{ ...topology.nodes[0], scope }],
      scope: selection.path, scopeMode: selection.mode, publication: "v1" },
      { headers: proof(selection.path, selection.mode) }));
    await expect(read).rejects.toThrow("图谱缺少有效的范围或版本");
  }
});
