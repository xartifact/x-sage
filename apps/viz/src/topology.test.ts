import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { fetchConceptBody, fetchTopology } from "./api";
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
