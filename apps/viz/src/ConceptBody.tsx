import { useEffect, useState } from "react";
import { Button } from "@/components/ui/button";
import { fetchConceptBody } from "./api";
import MarkdownContent from "./MarkdownContent";

type Result = { body: string } | { error: string };

export default function ConceptBody({ kb, slug, token }: { kb: string; slug: string; token: string }) {
  const [result, setResult] = useState<Result | null>(null);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    fetchConceptBody(kb, slug, token, controller.signal).then(
      (body) => { if (!controller.signal.aborted) setResult({ body }); },
      (error) => { if (!controller.signal.aborted) setResult({ error: String(error) }); },
    );
    return () => controller.abort();
  }, [kb, slug, token, attempt]);

  if (!result) return <p role="status">正在加载正文…</p>;
  if ("error" in result) return (
    <div role="alert" className="space-y-2">
      <p>正文加载失败。{result.error}</p>
      <Button variant="outline" size="sm" onClick={() => {
        setResult(null);
        setAttempt((n) => n + 1);
      }}>重试加载正文</Button>
    </div>
  );
  return <MarkdownContent content={result.body} />;
}
