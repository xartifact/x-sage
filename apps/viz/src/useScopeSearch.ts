import { useEffect, useMemo, useState } from "react";
import { PublicationMismatch, searchConcepts } from "./api";
import type { GraphData, ScopeSelection } from "./types";

export function useScopeSearch(kb: string, token: string, selection: ScopeSelection, query: string, graph: GraphData | null, reload: () => Promise<void> | undefined) {
  const [attempt, setAttempt] = useState(0);
  const retry = () => setAttempt(value => value + 1);
  const keyword = query.trim();
  const [recheck, setRecheck] = useState(0);
  // A refreshed topology can re-run this effect. Keep one retry per request across graph replacements.
  const budget = useMemo(() => ({ remaining: 1 }), [kb, token, selection, keyword, attempt]);
  const request = useMemo(() => keyword && graph
    ? { kb, token, selection, keyword, graph } : null, [kb, token, selection, keyword, graph, budget, recheck]);
  const [result, setResult] = useState<{ request: typeof request; ids: string[]; error: string } | null>(null);
  useEffect(() => {
    if (!request) return;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      searchConcepts(request.kb, request.token, request.keyword, request.selection, request.graph, controller.signal).then(
        ids => { if (!controller.signal.aborted) setResult({ request, ids, error: "" }); },
        async e => {
          if (controller.signal.aborted) return;
          if (e instanceof PublicationMismatch && budget.remaining > 0) {
            budget.remaining--;
            await reload();
            if (!controller.signal.aborted) setRecheck(n => n + 1);
          } else {
            setResult({ request, ids: [], error: String(e) });
          }
        },
      );
    }, 150);
    return () => { clearTimeout(timer); controller.abort(); };
  }, [request, budget, reload]);
  if (!request) return { retry, ids: undefined, pending: false, error: "" };
  if (result?.request !== request) return { retry, ids: [], pending: true, error: "" };
  return { retry, ids: result.ids, pending: false, error: result.error };
}
