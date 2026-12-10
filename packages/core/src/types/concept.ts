import { z } from "zod";

export const EdgeTypeSchema = z.enum([
  "is-a",
  "part-of",
  "depends-on",
  "enables",
  "contradicts",
  "instantiates",
  "analogous-to",
]);

export const ConfidenceSchema = z.enum([
  "confirmed",
  "hypothetical",
  "contested",
]);

export const SourceSchema = z.enum([
  "personal",    // 个人观点、立场、方法论
  "domain",      // 来自某个思想领域的客观描述
  "synthesis",   // 对多个领域材料的综合再建构
]);

/**
 * A concept id that can be used as a filename.
 *
 * Ids address files (`concepts/<layer>/<id>.md`), so the character class is
 * deliberately narrower than "any string": no `/`, no `.`, no leading dash, no
 * `..`. Without this, an id from a request body becomes a path, and a merge
 * writes outside the KB.
 */
export const ConceptIdSchema = z.string().regex(
  /^[a-z0-9][a-z0-9-]*$/,
  'Must be a lowercase slug: [a-z0-9-], starting with a letter or digit'
);

// target 格式：本 KB 内用 "concept-id"，跨 KB 用 "kb-id::concept-id"。
// 语法保留跨库形式，但结构化存储一库一数据库，无法解析另一库的行：
// 离线导入和原生关系写入都会显式拒绝跨库目标。
const ConceptRefSchema = z.string().regex(
  /^[a-z0-9-]+(::([a-z0-9-]+))?$/,
  'Must be "concept-id" or "kb-id::concept-id"'
);

export const EdgeSchema = z.object({
  type: EdgeTypeSchema,
  target: ConceptRefSchema,
  confidence: ConfidenceSchema.default("confirmed"),
});

export const ScopePathSchema = z.string().min(1).max(200).regex(/^[a-z0-9-]+(?:\.[a-z0-9-]+){0,7}$/);

const frontmatter = z.object({
  scope: ScopePathSchema.optional(),
  id: z.string().min(1),
  atom: z.string().min(1).max(200),
  layer: z.union([
    z.literal(0),
    z.literal(1),
    z.literal(2),
    z.literal(3),
  ]),
  domain: z.array(z.string()).min(1),
  confidence: ConfidenceSchema,
  source: SourceSchema,
  triggers: z.array(z.string()).min(1),
  // `requires` and `enables` are derived from `edges` (depends-on / enables).
  // They used to be hand-maintained duplicates; 8 of 18 enables entries had
  // already drifted from the edge list, so the edges are now the only source.
  edges: z.array(EdgeSchema).default([]),
});

// Preserve the legacy representation internally so existing revision digests stay stable.
export const ConceptFrontmatterSchema = z.preprocess((value, ctx) => {
  if (!value || typeof value !== "object" || !("tags" in value)) return value;
  if ("domain" in value && JSON.stringify(value.domain) !== JSON.stringify(value.tags)) {
    ctx.addIssue({ code: "custom", message: "Conflicting tags and domain" });
    return z.NEVER;
  }
  return { ...value, domain: value.tags };
}, frontmatter);

export type EdgeType = z.infer<typeof EdgeTypeSchema>;
export type Confidence = z.infer<typeof ConfidenceSchema>;
export type Source = z.infer<typeof SourceSchema>;
export type Edge = z.infer<typeof EdgeSchema>;
export type ConceptFrontmatter = z.infer<typeof ConceptFrontmatterSchema>;

export type ConceptFile = {
  frontmatter: ConceptFrontmatter;
  molecule: string;
  filePath: string;
};
