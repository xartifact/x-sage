---
name: x-sage
description: x-sage 仓库本身的开发工作手册：架构分层约束、双权威（Bun service / Rust sage-db）边界、关系代数与置信度不变量、改动哪些文件要跑哪些门、部署与版本三元组。当在 x-sage 仓库里新增命令、改语义层、改 schema、改部署或排查 CI 时就使用；日常查概念库用 x-sage-kb，用 CLI 操作服务用 x-sage-cli。
---

# x-sage 项目本身

**它是什么**：一个 AI-Native 概念知识库。概念按 L0–L3 分层，边有形式语义（传递/对称/无环/层次），
读取时计算传递闭包与对称补全，而不是语义相似度。AI 通过「MANIFEST 永驻 + 按需激活概念」
工作，并把发现写回成待审提案。

**它不是什么**：文档库、向量库、以及——最重要的——**没有本地模式**。

## 一条主约束：服务端是唯一权威

```
apps/cli (REST client)   apps/viz (SPA, /api/viz)
          \                  /
           apps/server (HTTP adapter: 鉴权/压缩/上限/静态托管)
                     |
        packages/service (handleRequest + render.ts — 路由与渲染的唯一所在)
                     |
        packages/core (纯函数：解析、图算法、schema)
```

- `packages/service` **不得依赖 hono**，也不得返回 `Response`：它产出 `{status, contentType, body}`，
  由 `apps/server` 转成 HTTP。CLI 与 server 因此不可能各说各话。
- `apps/cli` 只做 argv → 请求路径的映射，外加退出码；渲染全部在服务端。
  在 CLI 里加渲染逻辑 = 制造第二条真源。
- `apps/viz` 不读 KB 文件。图谱走 `GET /api/viz?view=topology`：同一份 nodes/edges/meta，但不含 `molecule`；前端带 `If-None-Match` 复用它上次拿到的 `ETag`，命中就收 `304`（校验符是当前发布本身，不是 TTL），选中概念时才单独取 `GET /api/concepts/<id>/body`。完整的 `GET /api/viz`（含 `molecule`）保留为兼容面，供旧客户端与导出使用。
- 任何「让客户端读本地 KB 文件」的改动都违反主约束，无论多方便。

改语义之前先读 [docs/architecture.md](docs/architecture.md)、
[docs/edge-semantics.md](docs/edge-semantics.md)、[docs/concept-layers.md](docs/concept-layers.md)。

## 双权威：Markdown 与 Rust sage-db

生产是 Rust `x-sage-db`；`apps/server` 通过私有连接暴露 REST。Markdown 现在是开发 fixture
与旧库导入输入。判断当前权威**只看健康响应，不看代码注释**：

```bash
x-sage status    # authority: "sage-db" | "markdown", mode, databaseReady
```

- `authority: "sage-db"` + `mode: "active"` + `databaseReady: true` → 生产路径。
- 未接线的操作返回 `503 Operation is not connected to x-sage-db`。这是**配置事实**，
  不是 bug：不要为了让某个命令「能跑」而在 service 里补一条本地回退。
- `sage-db/crates/*` 的依赖方向由 `scripts/ci.sh` 逐条断言，包括「直接依赖必须等于允许清单」。
  新增一个 crate 依赖是一次**需要显式批准**的变更，不是顺手加。

## 语义层不变量（改这里先想清楚）

边的形式语义是单一真源，在 `packages/core/src/graph/semantics.ts`：

| 边 | 传递 | 对称 | 无环 | 层次规则 |
|---|---|---|---|---|
| `is-a` | 是 | 否 | 是 | `to-abstract`（只可指向同等或更抽象层） |
| `part-of` | 是 | 否 | 是 | `to-abstract` |
| `depends-on` | 是 | 否 | 是 | `any`（前置可以在任何层） |
| `instantiates` | 否 | 否 | 是 | `to-abstract` |
| `enables` | 否 | 否 | 否 | `any` |
| `contradicts` / `analogous-to` | 否 | **是** | 否 | `any` |

三条刻意的非本体决定，破坏它们就是回归：

1. **`enables` 不是 `depends-on` 的逆**。`risk`/`decision` 互相 enable 却没有先后；
   派生逆边会造出假环。
2. **`contradicts` 不是 `owl:disjointWith`**，不做互斥校验。一个概念可以同时是 X 的特例
   又与 X 对立（`goal-drift`、`latent-goal`、`pseudo-need` 正是如此）。这是 KB 最有价值的结构。
3. **置信度沿路径取最弱**（`confirmed > hypothetical > contested`），**同类事实存在多条独立路径时取最强**。
   派生结论的可信度不高于其最佳证明链上最弱一环。native 模式由数据库规则按全部支撑计算
   （`formal-v1` 的最宽菱形即多路径取 max）；Bun 的 Markdown 闭包只记首次 BFS 命中的一条见证，
   两者对同一事实可能给出不同置信度，以数据库为准。

其他必须守住的：

- `depends-on` 的传递闭包决定**加载顺序**，推理是路径依赖的。
- `activate` 的遍历是**双向**的：邻居集合按边两端扩展（Rust `Projection::visit` 与 Bun `traverse`
  都是 `direction: both`）。但 `REQUIRES`（`depends-on` 闭包）与 `LOAD-NEXT`（`enables`）只列出
  **出边**。要显式看「谁指向 X」，用 `edges <id> --dir in`；它给出带方向的入向命中，
  `activate` 的邻居列表不区分方向。
- 正文（molecule）不参与 `graph.json` / `MANIFEST.md` 生成，合并正文提案后无需重建产物。
- 写 KB 文件一律 `writeFileAtomic`（同目录临时文件 + rename），并发合并走 `withKbLock`。
  裸 `writeFile` 会截断后写入，崩溃即留下不可解析的概念文件。

## 阶段一范围检索（US-587 候选）

Rust 的 `ScopeIndex` 将活动 Term 的定位路径与 RecordKey 排序。exact 访问相等切片，subtree 另取完整段后代切片；基础图继续用 CSR。目录只在内存中保留，以完整 `ViewBasis`（KB UUID、版本、manifest 哈希）复用。无关发布也允许触发重建。预算不足的冷构建返回 `INDEX_NOT_READY`；回归检验应同时覆盖基础图可读、旧目录失效和下次重试。

Bun 按请求、所选 KB 的 catalog 配置、内置 subtree 依次解析模式。验证范围搜索时，核查每个命中的实际路径和发布依据。直读先精确校验起点，匹配后保留跨范围闭包。旧后端忽略参数时，客户端和网关应拒绝使用缺乏范围证明的成功响应。对旧格式做字节对照；原有客户端也会显式传 `format=json`。阶段一的存储、查询和真实链路验收矩阵见[设计草案](../../docs/design/term-scope-stage1.md)。

## 仓库布局

```
packages/core/      纯函数：图算法、schema、manifest、proposals、checkpoint、fs 原语
packages/service/   用例 + 路由 + 渲染（api.ts / render.ts）；不依赖 hono
packages/protocol/  sage-db 生成代码（由 tools/generate-sage-db-protocol.ts 产出，勿手改）
apps/cli/           REST 客户端（index/config/build-info）
apps/server/        HTTP 适配器 + 私有 native 接线
apps/viz/           SPA
sage-db/crates/     Rust 权威库（types/format/store/kernel/infer/reference/query/protocol/server/migrate）
kb/<kb-id>/         知识库数据；production 走 sage-db，Markdown 供开发与导入
skills/             agent 侧技能（x-sage / x-sage-cli / x-sage-kb）
deploy/native-candidate/  生产切换脚本
tools/              生成器与离线运维
```

概念文件的 frontmatter 是契约：`id`、`atom`（≤200 字符）、`layer`、`domain`、`confidence`、
`source`、`triggers`、`edges[]`。`kb-id::concept-id` 跨库语法是**保留的**，实现拒绝它。

## 验证：按改动面选门

```bash
bun run typecheck     # 5 个包
bun test              # 全部 TS 测试（数百个，秒级）
bun run ci            # typecheck + 契约测试 + 全测试 + KB/图校验 + Rust 全部门
```

`bun run ci` 里的门都是**必过门**，缺 Cargo.toml / 缺 toolchain 是错误而不是跳过：

- 协议生成必须与权威一致：`bun tools/generate-sage-db-protocol.ts --check`
  （改了 `.proto` 或生成器就必须重新生成，并提交 `packages/protocol/src/generated.ts`）
- toolchain 由 `sage-db/rust-toolchain.toml` 钉住，`rustc --version` 必须等于它
- `cargo fmt --check`、`clippy -D warnings`、`cargo test --locked`
- crate 依赖方向与「直接依赖允许清单」

按改动选最小门：

| 改了什么 | 跑什么 |
|---|---|
| `packages/core` 语义（关系代数/闭包/层向） | `bun test`（语义回归都在这层） |
| `packages/service` 路由/渲染 | 该路由的 service 测试 + `apps/cli` 契约测试 |
| `apps/cli` 命令或退出码 | `bun test apps/cli` |
| 安装器 / 部署 / 镜像 | `bun test scripts/` |
| Rust 或 `.proto` | `bun run ci`（Rust 门不可省） |

`scripts/ci.sh` 与 CI 是**同一个脚本**，本地过就等于 CI 过；不要另写一套本地门。

## 部署与版本三元组

- 镜像把 `APP_VERSION` / `GIT_COMMIT_HASH` / `BUILD_REF` **烘焙进 ENV**。compose 里不得用
  `${GIT_COMMIT_HASH:-unknown}` 覆盖它们，否则部署侧的版本断言永远对不上。
- `x-sage --version` 读 `build-manifest.json`（安装版）或 git（源码树），必须报出真实 commit。
  报 `unknown` 是失败，不是可接受的降级。
- 生产切换走 `deploy/native-candidate/release-bun.sh`：先验证钉住的 Rust 源与网关，再切 Bun 槽位，
  失败保留旧镜像可回滚。不要手工改 `bun.env` 后直接重启。
- 版本断言失败时先查「跑的是哪个镜像 / 哪个 commit」，再查代码。

## 改代码时的常见陷阱

- **不要在 service 里加 hono 或 Response**：分层契约有测试盯着，而且它保证 CLI 与 server 一致。
- **不要手改 `packages/protocol/src/generated.ts`**：改生成器或 `.proto`，然后重新生成。
- **不要给 CLI 加「本地兜底」**：不可达就报错，让调用者看见真实状态。
- **不要在 `proposals/` 之外直接改概念正文**：正文提案带 `expectedRevision`，
  是防止并发覆盖的唯一机制；绕过它等于接受静默丢写。
- **不要扩大 `frontier add` 的职责**：它只往「未决概念」表追加一行；概念间矛盾用
  `contradicts` 关系提案表达。其余 Frontier 章节由服务维护者处理。
- **`bun run ci` 的 KB 校验用进程内 app 跑同一 dispatcher**，不需要常驻服务；
  加校验规则时改 `packages/core` 的校验实现，不要在 CI 脚本里另写一份。
- 中文标题与代码注释并存是仓库现状，保持一致；提交信息用仓库既有风格。

## 文档索引

| 文档 | 内容 |
|---|---|
| [docs/architecture.md](docs/architecture.md) | 架构总览、AI-Native 原则、REST、写入约束 |
| [docs/edge-semantics.md](docs/edge-semantics.md) | 边的关系代数、读取时推理、双真源收敛记录 |
| [docs/concept-layers.md](docs/concept-layers.md) | L0–L3 判定标准 |
| [docs/deployment.md](docs/deployment.md) | 镜像、CI、x99 上线、故障排查 |
| [docs/design/system.md](docs/design/system.md) | sage-db 范围、crate 边界、不变量、P0–P5 验收 |
| [docs/design/native-cli.md](docs/design/native-cli.md) | 私有 Rust 命令与角色凭据 |

设计文档是**决定索引**，不是替代规格：只读与本次任务相关的小节。
历史任务文件不覆盖更晚的显式发布决定。
