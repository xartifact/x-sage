---
name: x-sage-cli
description: 使用 x-sage CLI 操作概念知识库服务：连接解析优先级、输出格式协商、退出码约定、读写命令分组与常见误用。当需要执行 x-sage 命令、排查连不上/401/退出码异常，或把 CLI 接进脚本与 CI 时使用；知识库语义与写回策略见 x-sage-kb，仓库开发见 x-sage。
---

# x-sage CLI

`x-sage` 是**纯 REST 客户端**：没有本地模式，不读任何 KB 文件，也不做图计算。
文本、表格、diff 全部由服务端渲染。所以「命令报错」几乎总是连接、鉴权或服务端状态，
而不是本地数据问题。

## 第一步：确认服务端，而不是猜

```bash
x-sage status        # 或 curl -fsS "$X_SAGE_SERVER/api/health"
```

判读返回：

| 字段 | 期望 | 不符时的含义 |
|---|---|---|
| `ok` | `true` | 服务不可用 |
| `authority` | `sage-db`（生产）或 `markdown`（本地开发） | 连到了错误的部署 |
| `mode` | `active` | 只读/迁移中，写操作会被拒 |
| `databaseReady` | `true` | 权威库未就绪，读也会 503 |

`status` 在服务不健康时**以非零码退出**——脚本里可以直接用，不要只看输出文本。

## 连接解析顺序

优先级从高到低，第一个命中生效：

1. `--server` / `--token`
2. `X_SAGE_SERVER` / `X_SAGE_TOKEN`
3. `~/.config/x-sage/config.toml`（遵循 `XDG_CONFIG_HOME`）

```toml
# chmod 600
server = "https://x-sage.example.com"
token = "..."        # 仅写操作需要；读操作留空即可
```

- **空环境变量等于「未配置」**，不会遮住配置文件——故意为之，空 `X_SAGE_SERVER` 不该让所有命令失败。
- token 放配置文件而不是 shell rc：rc 常被复制进 dotfiles 仓库与备份。
- 临时对比两个部署：`X_SAGE_SERVER=http://127.0.0.1:3001 x-sage activate decision`。
- `--kb <id>` 选择知识库（`kb` 是全局 flag，位置不敏感，但不要和命令的同名参数混用）；可选项用 `x-sage kb list` 查。

## 输出格式协商

CLI 默认取服务端渲染的 `text`（面向推理），`--json` 才拿结构化响应：

```bash
x-sage search 决策                    # text
x-sage search 决策 --format manifest  # 表格，适合会话开卷
x-sage activate decision              # AI 文本：ATOM/EDGES/REQUIRES/LOAD-NEXT + molecule
x-sage activate decision --format human   # 原样 markdown，给人读
x-sage activate decision --json           # JSON（含 markdown 字段）
x-sage edges decision --json              # 供 jq
```

`validate` 是例外：报告**总是写 stdout**（即使失败），失败只体现在退出码上——
这样 `| grep` 与 CI 日志都能看到内容，而不是被丢进 stderr。

## 退出码

| 码 | 含义 | 处理 |
|---|---|---|
| `0` | 成功 | — |
| `1` | 请求失败、校验未通过、或用法错误 | 看 stderr；用法文本写 stdout |
| `2` | native 写操作的**结果未确认** | 用原 request id 查 `outcome`，不要重试 |

`2` 只出现在 `native` 子命令：请求可能已提交但回执丢失。盲目重试会重复写入。

`--version` 完全本地：不读配置、不连服务。配置坏了也要能用它诊断。

## 命令分组

```bash
# 读
status                      # 健康与权威
kb list | meta [--identity] # 知识库列表 / 元数据
manifest [--write]          # 全局原子索引；--write 让服务端重生成
search <kw> | activate <id> | edges <id> | path <a> <b>

# 写（需要 token）
concept body <id> [--format markdown]
concept create <request.json|->
propose-edge <from> <type> <target> [--confidence C]
refine-atom <id> --atom "..." [--reason "..."]
refine-body <id> --file <path|-> --expected-revision <rev> --reason "..."
proposals list | show <file> | merge [file|all]

# 校验与产物
validate [--graph]          # 文件；--graph 加完整性与投影过期检查
graph read | export <path> [--semantic]
graph generate [--manifest]

# 会话状态
checkpoint create <id> [session]
checkpoint read <id> [session]
checkpoint save -           # 从 stdin 读完整快照

# 私有 Rust 服务（管理员给的地址与角色凭据）
native handshake|submit|review|commit|outcome <request.json|->
native read-term-text|read-term-document|read-term-activation <request.json|->
native frontier | proposals [id] [--status S] [--preview]
native frontier-document read | write <request.bin|->
native revision <id> [--revision <number>]

# 静态前端数据
viz stats | viz export <path>

# 离线运维：必须有源码检出
admin archive|plan|import|backup|restore [--workspace <x-sage checkout>] ...
```

## 容易踩的坑

- **`graph export` 必须给路径**，没有默认值：仓库里的 `public/` 早已删除，写死一个默认路径等于制造过期副本。
- **`checkpoint save -` 只读 stdin**。客户端不可能读服务端的文件路径，所以 `save <path>` 不是「读那个文件」。
- **`checkpoint create` 写的是空骨架**（`established: []`），内容要自己补：`read` → 改 → `save -`。
- **`admin` 不是远程命令**：它在本地起 `cargo`，用 `sage-db/rust-toolchain.toml` 钉住的工具链跑 `sage-db-admin`；没有源码检出就报错退出。
- **`knowledge` 已退役**，只回一句提示；旧文档里的 `knowledge status/propose/review` 全部失效。
- **`proposals merge` 是应用，不是提出**。写回一律先提案，由获授权的人 merge。
- **不要用 `activate` 代替入向查询**：`activate` 只沿出边遍历，问「谁指向它」用 `edges <id> --dir in`（差一到两个数量级的上下文）。
- **`--json` 与 `--format` 不叠加**：`--json` 优先，且部分命令的 `--format` 只接受特定值（`activate` 只认 `human`）。

## 服务端拒绝的信号

- `401` + `Unauthorized: a Bearer token is required for write requests`：写请求没带 token，
  或 token 不对。读请求不受影响——先确认是**写**失败还是全部失败，再查配置优先级。
- `503` + `Operation is not connected to x-sage-db`：该操作在当前部署未接线（例如只读权威、未启用某类写）。这不是网络错误，重试无用。
- `409`：乐观并发冲突（`expected-revision` 落后）、概念已存在，或 legacy 提案的 atom/正文基线对不上。重新读取 revision 再提交。
- `422`：校验拒绝（例如提案指向尚未建立的目标）。提案保留在 pending，等目标存在再 merge。

## 自检

```bash
x-sage --version                      # 本地：版本 + commit + ref
x-sage status                         # 服务端可达且数据库就绪
x-sage validate --graph               # 图完整性 + 投影是否过期
command -v -a x-sage                  # PATH 上是否还有更早的旧入口
```

多个 `x-sage` 同时存在时，只有 PATH 里第一个会执行。装完新版本后这一步不是可选的。

### 库内范围与主题标签

`x-sage search 模型 --scope science` 使用当前库的默认模式。原生库目录的每个条目可以设置 `defaultScopeMode`，单库环境使用 `X_SAGE_DB_DEFAULT_SCOPE_MODE`。开发用 Markdown registry 条目使用相同的配置字段。允许值为 `exact` 和 `subtree`，缺省为 `subtree`。

- `x-sage search 模型 --scope science --scope-mode exact --json` 只查指定位置。本次覆盖不会修改库设置。省略范围路径时搜索全库。
- `x-sage viz stats --scope science --scope-mode subtree` 统计当前位置及其子路径。REST 使用 `GET /api/viz?view=topology&scope=science&scopeMode=subtree`。
- `x-sage activate earth --scope science.planet` 校验精确位置。位置不同或条目未设置位置时返回 `SCOPE_MISMATCH`。
- `x-sage concept create request.json` 接收 `{"frontmatter":{...},"body":"..."}`。在 frontmatter 使用 `tags` 或旧字段 `domain` 指定有序主题标签，可另设 `scope`。同时提交两个标签字段时，值及顺序须一致。

`graph read --scope science --semantic` 仅显示两端位于所选范围的边。派生关系按完整知识库推导，因此其 `derived` 证据链可以引用范围外的中间概念。范围只限制展示。范围图 JSON 的 `meta.conceptCount` 和 `meta.edgeCount` 对应该次响应的节点、边数。

旧客户端使用默认或显式 JSON 格式时，仍读取原有字段。CLI 加 `--scope-fields`（REST 为 `scopeFields=true`）可读取 `tags`、`domain` 和实际位置。限定范围时，每个搜索命中携带自己的精确位置。范围图与搜索的 `publication` 相同才可合并显示。CLI 校验响应头 `X-Sage-Scope` 和 `X-Sage-Scope-Mode`，旧服务未确认范围时返回失败。

通过原生库的公共 REST 服务提交待审新概念，使用 `POST /api/proposals`，JSON 包含 `kind: "term-create"`、`frontmatter`、`body` 与 `reason`。主题标签和精确路径随草稿一同审阅。响应中的 `id` 为待审提案标识，此时概念尚未发布。

`x-sage proposals create request.json` 提交同一草稿，文件内可省略 `kind`，也可用 `-` 从 stdin 读取。使用 `x-sage proposals list --scope-fields` 查看新增概念提案，再用 `x-sage proposals show prp_1 --json` 核对范围、标签和正文。使用预览中的 `proposal.revision` 和 `payloadSha256` 单独审阅该提案：

```bash
x-sage proposals approve prp_1 --revision "$revision" --payload-sha256 "$digest" --note "已核对范围与正文"
```

将 `approve` 换成 `reject` 即可拒绝。预览过期时服务返回 HTTP 409，需重新查看提案。
