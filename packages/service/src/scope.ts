import { ScopePathSchema } from "@x-sage/core/types";
import { ApiError } from "./http.ts";

export type ScopeMode = "exact" | "subtree";
export interface ScopeSelection {
  scope: string;
  scopeMode: ScopeMode;
}

export function configuredScopeMode(value: unknown): ScopeMode | undefined {
  if (value === undefined || value === "exact" || value === "subtree") return value;
  throw new Error("Invalid defaultScopeMode (expected exact or subtree)");
}

export function requestScope(
  query: { scope?: string | undefined; scopeMode?: string | undefined },
  path: string, method: string, defaultMode?: ScopeMode,
): ScopeSelection | undefined {
  const { scope, scopeMode } = query;
  if (scope === undefined && scopeMode === undefined) return undefined;
  if (!ScopePathSchema.safeParse(scope).success || scope === undefined) throw new ApiError(400, "Invalid or missing scope");
  const range = path === "/search" || path === "/viz" || path === "/graph";
  if (method !== "GET" || (!range && !/^\/concepts\/[^/]+(?:\/body)?$/.test(path))) {
    throw new ApiError(400, "Scope is unsupported for this operation");
  }
  if (scopeMode !== undefined && (!range || (scopeMode !== "exact" && scopeMode !== "subtree"))) {
    throw new ApiError(400, "Invalid scopeMode for this operation");
  }
  return { scope, scopeMode: range ? scopeMode ?? defaultMode ?? "subtree" : "exact" };
}

export function matchesScope(path: string | undefined, selection: ScopeSelection): boolean {
  return path === selection.scope || (selection.scopeMode === "subtree" && !!path?.startsWith(selection.scope + "."));
}
