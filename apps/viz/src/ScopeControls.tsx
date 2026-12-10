import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { scopePathPattern, wholeKb, type ScopeMode, type ScopeSelection } from "./types";

export function scopePaths(nodes: readonly { scope?: string }[]) {
  const paths = new Set<string>();
  for (const node of nodes) {
    if (!node.scope) continue;
    const segments = node.scope.split(".");
    for (let n = 1; n <= segments.length; n++) paths.add(segments.slice(0, n).join("."));
  }
  return [...paths].sort();
}

export default function ScopeControls({ selection, effectiveMode, paths, onChange }: {
  selection: ScopeSelection;
  effectiveMode: ScopeMode | undefined;
  paths: string[];
  onChange: (selection: ScopeSelection) => void;
}) {
  const [draft, setDraft] = useState(selection.path);
  return <form className="flex flex-wrap items-center gap-2 px-1 text-sm" aria-label="图谱与搜索范围"
    onSubmit={(event) => {
      event.preventDefault();
      onChange(draft ? { path: draft, mode: selection.mode } : wholeKb);
    }}>
    <label htmlFor="scope-path">范围路径</label>
    <Input id="scope-path" className="w-44" list="scope-paths" value={draft}
      placeholder="例如 science.physics" pattern={scopePathPattern} maxLength={200}
      title="最多 8 段，用点分隔，每段可用小写字母、数字及连字符"
      onChange={(event) => setDraft(event.target.value)} />
    <datalist id="scope-paths">{paths.map(path => <option key={path} value={path} />)}</datalist>
    <Button type="submit" variant="outline" size="sm" disabled={draft === selection.path}>应用范围</Button>
    <label>匹配方式 <select value={selection.mode} disabled={!selection.path}
      onChange={(event) => onChange({ ...selection, mode: event.target.value as ScopeSelection["mode"] })}>
      <option value="default">知识库默认</option><option value="exact">仅此路径</option><option value="subtree">含子路径</option>
    </select></label>
    <span role="status" className="text-muted-foreground">
      {selection.path ? `${selection.path} · ${effectiveMode === "exact" ? "仅此路径" : effectiveMode === "subtree" ? "含子路径" : "等待确认"}` : "全库"}
    </span>
    {selection.path && <Button variant="ghost" size="sm" type="button"
      onClick={() => { setDraft(""); onChange(wholeKb); }}>返回全库</Button>}
  </form>;
}
