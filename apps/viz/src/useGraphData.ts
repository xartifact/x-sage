import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ApiError, fetchTopology, type TopologySnapshot } from "./api";
import type { GraphData } from "./types";

interface GraphState {
  data: GraphData | null;
  version: number;
  error: string | null;
  updated: string;
}

// Each workspace polls with its own credentials and validator. Explicit refresh
// supersedes an in-flight poll so a read started before an edit cannot win.
export function createTopologyPoll(kb: string, token: string, publish: (state: GraphState) => void) {
  let snapshot: TopologySnapshot | null = null;
  let version = 0;
  let updated = "";
  let pending: AbortController | null = null;

  async function refresh(force = false) {
    if (pending && !force) return;
    pending?.abort();
    const controller = new AbortController();
    pending = controller;
    try {
      const next = await fetchTopology(kb, token, snapshot, controller.signal);
      if (controller.signal.aborted) return;
      if (next !== snapshot) version++;
      snapshot = next;
      updated = new Date().toLocaleTimeString();
      publish({ data: next.data, version, updated, error: null });
    } catch (e) {
      if (controller.signal.aborted) return;
      if (e instanceof ApiError && (e.status === 401 || e.status === 403)) snapshot = null;
      publish({ data: snapshot?.data ?? null, version, updated, error: String(e) });
    } finally {
      if (pending === controller) pending = null;
    }
  }
  return { refresh, cancel: () => pending?.abort() };
}

export function useGraphData(kb = "", token = "") {
  const scope = useMemo(() => ({ kb, token }), [kb, token]);
  const [result, setResult] = useState<(GraphState & { scope: typeof scope }) | null>(null);
  const refreshNow = useRef<() => void>(null);
  const reload = useCallback(() => refreshNow.current?.(), []);

  useEffect(() => {
    const poll = createTopologyPoll(scope.kb, scope.token, (state) => setResult({ ...state, scope }));
    const refresh = () => { void poll.refresh(); };
    refreshNow.current = () => { void poll.refresh(true); };
    refresh();
    const timer = setInterval(() => {
      if (!document.hidden) refresh();
    }, 3000);
    window.addEventListener("focus", refresh);
    return () => {
      poll.cancel();
      refreshNow.current = null;
      clearInterval(timer);
      window.removeEventListener("focus", refresh);
    };
  }, [scope]);

  const current = result?.scope === scope ? result : null;
  return {
    data: current?.data ?? null, version: current?.version ?? 0,
    error: current?.error ?? null, updated: current?.updated ?? "",
    loading: !current, reload,
  };
}
