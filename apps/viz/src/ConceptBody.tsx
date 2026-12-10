import { useEffect, useMemo, useState } from "react";
import { Button } from "@/components/ui/button";
import { fetchConceptBody } from "./api";
import MarkdownContent from "./MarkdownContent";

type Result = { body: string } | { error: string };

export default function ConceptBody({ kb, slug, token, scope }: { kb: string; slug: string; token: string; scope?: string | undefined }) {
  const [attempt, setAttempt] = useState(0);
  const request = useMemo(() => ({ kb, slug, token, scope }), [kb, slug, token, scope, attempt]);
  const [response, setResponse] = useState<{ request: typeof request; result: Result } | null>(null);
  useEffect(() => {
    const controller = new AbortController();
    fetchConceptBody(request.kb, request.slug, request.token, controller.signal, request.scope).then(
      (body) => { if (!controller.signal.aborted) setResponse({ request, result: { body } }); },
      (error) => { if (!controller.signal.aborted) setResponse({ request, result: { error: String(error) } }); },
    );
    return () => controller.abort();
  }, [request]);

  const result = response?.request === request ? response.result : null;
  if (!result) return <p role="status">正在加载正文…</p>;
  if ("error" in result) return (
    <div role="alert" className="space-y-2">
      <p>正文加载失败。{result.error}</p>
      <Button variant="outline" size="sm" onClick={() => {
        setAttempt((n) => n + 1);
      }}>重试加载正文</Button>
    </div>
  );
  return <MarkdownContent content={result.body} />;
}
