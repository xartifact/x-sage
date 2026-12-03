# x-sage

面向大模型的概念知识库。概念按 L0–L3 分层，边有形式语义（传递/对称/无环/层次），
服务端读取时计算传递闭包与对称边，客户端（CLI、浏览器）通过 REST 使用它。

生产的知识库权威是 Rust [`sage-db`](sage-db/README.md)（`authority: "sage-db"`）；
`kb/` 下的 Markdown 是开发 fixture 与旧库导入输入。判断当前权威只看
`x-sage status`，不要看文档措辞。

生产：<https://x-sage.ts.xartifact.dev>

该域名解析到 Tailscale 私网地址（`100.80.110.125`），**只在 tailnet 内可达**；离开 tailnet
会连接失败，此时 CLI 报 `cannot reach`，不是服务异常。公网入口尚未建立。

## 形态

标准 C/S：服务端是唯一读得到知识库的组件。CLI 与可视化都是它的 REST 客户端，
**客户机不携带任何 KB 文件**，也没有本地模式。

```
apps/server    HTTP 适配器（鉴权、压缩、上限、静态托管）
apps/cli       REST 客户端：一次命令一次请求
apps/viz       浏览器端知识图谱
packages/service  用例与路由（不依赖 Hono）
packages/core     解析、图算法、schema、提案与合并
kb/<id>/          知识库数据
```

## 安装 CLI 与 Skill（联网，无需克隆）

```bash
curl -fsSL https://raw.githubusercontent.com/xartifact/x-sage/main/scripts/install-cli.sh | bash
```

只依赖 [Bun](https://bun.sh) 与 `curl`。安装器会先把分支/tag 解析成一个明确的 40 位 commit，
再按该 commit 下载 CLI 与**全部**技能，所以一次安装内部不会混版。

```
~/.local/bin/x-sage                                      wrapper（真实文件）
~/.local/lib/x-sage/current -> versions/<commit>         当前版本（唯一原子切换点）
~/.local/lib/x-sage/versions/<commit>/cli/src/*.ts        CLI 源码（index / config / build-info）
~/.local/lib/x-sage/versions/<commit>/skills/<skill>/     Skill（x-sage / x-sage-cli / x-sage-kb）
~/.local/lib/x-sage/versions/<commit>/build-manifest.json `x-sage --version` 读取的版本身份
~/.local/lib/x-sage/skill-backups/                       被替换的 Skill 备份
~/.agents/skills/<skill>/SKILL.md                        安装后的 Skills
```

`@x-sage/service` 在客户端只有 `import type`，编译期即被擦除，所以装几个源文件就够，
不需要克隆仓库或安装 workspace。

| 环境变量 | 作用 |
|---|---|
| `X_SAGE_REF` | 分支、tag 或完整 commit，默认 `main`；要可复现就传 commit |
| `X_SAGE_PREFIX` | 安装前缀，默认 `$HOME/.local` |
| `X_SAGE_BASE` | 源地址前缀，默认 GitHub raw；内网镜像用 |
| `X_SAGE_API` | 解析 commit 用的 API 前缀，默认 GitHub API |
| `X_SAGE_SKILLS_DIR` | Skill 目录，默认 `$HOME/.agents/skills` |
| `X_SAGE_SKILL_BACKUPS` | 被替换的 Skill 备份目录，默认 `$HOME/.local/lib/x-sage/skill-backups` |

固定到某个 commit（可复现安装）。变量必须在 `bash` 一侧：`VAR=x curl ... | bash` 只给
`curl` 赋值，管道右侧的 `bash` 收不到。

```bash
curl -fsSL https://raw.githubusercontent.com/xartifact/x-sage/main/scripts/install-cli.sh \
  | X_SAGE_REF=<完整40位commit> bash
```

`X_SAGE_REF` 接受分支、tag 或完整 commit；传 commit 时安装器跳过解析，也不再依赖 GitHub API。
传 commit 必须是包含 `apps/cli/src/build-info.ts` 与 `skills/x-sage-kb/SKILL.md` 的那一版，
否则安装会在下载阶段失败（旧版本保留）。

### 失败与回滚

安装是「先解析 commit → 下载到 staging → 冒烟通过 → 才切换」。任何一步失败都保留旧版本，
并打印 `nothing was installed`：

- commit 解析失败（分支不存在、无网络、API 限流）
- 任一文件缺失或返回 HTML（代理/门户劫持）
- 暂存 CLI 无法启动，或 `--version` 报出的 commit 与预期不符（混版）
- Skill 缺少 `name: x-sage-kb` 或未覆盖当前命令

每个 commit 装在 `~/.local/lib/x-sage/versions/<commit>/` 下，`current` 是指向其中一个的软链接，
安装只改这个链接。回滚有两种方式：

```bash
# 1) 切回上一个版本（安装器会在输出里打印确切的 previous 路径）
ln -sfn ~/.local/lib/x-sage/versions/<old-commit> ~/.local/lib/x-sage/current.new
bun -e 'require("node:fs").renameSync(process.argv[1], process.argv[2])' \
  ~/.local/lib/x-sage/current.new ~/.local/lib/x-sage/current
```

不要用 `mv` 替换这个链接：目标是指向目录的软链接时，BSD 与 GNU 的 `mv` 都会把源移进该目录，
而不是替换链接本身。`renameSync` 才是「替换这个目录项」。

安装中途失败时，脚本自己执行同样的回滚，并恢复原来的 `bin/x-sage` 入口。

Skill 已存在且内容不同（或本身是软链接）时，旧目录被移到
`~/.local/lib/x-sage/skill-backups/x-sage-kb.backup-<UTC 时间>/`，不会静默丢弃你的修改，
也不会写穿软链接指向的仓库。

**备份不能留在 skills 目录里**：`~/.agents/skills/` 下任何含 `SKILL.md` 的子目录都会被 agent
注册成一个技能，`x-sage-kb.backup-*` 会被当成同名技能的又一份，越早的越可能抢到正名。

**配置文件从不被覆盖**：`~/.config/x-sage/config.toml` 存在时安装器原样保留。

### PATH 上的旧入口

安装器只保证 `~/.local/bin/x-sage` 是新的，**不保证 `x-sage` 命令实际运行它**：如果 PATH 上
更靠前的目录里还有一个旧入口（例如从源码 `bun link` 装到 `~/.bun/bin/x-sage`，那是指向
工作树的软链接），`x-sage` 仍然跑旧的那个。安装器检测到这种情况会打印警告并指出先命中的路径。

处理方式：把 `~/.local/bin` 放到 PATH 前面，或删掉旧入口。**不要直接编辑那个旧软链接指向的文件**
——它就是仓库源码。

```bash
command -v -a x-sage      # 看全部命中项；第一个才是实际执行的
x-sage --version          # 确认报出的 commit 是刚装的那个
```

### 给 agent 的安装提示词（可直接粘贴）

在另一台机器上让 agent 完成安装时，把下面整段作为任务发给它：

```text
在这台机器上安装 x-sage（概念知识库 CLI + Skills），按顺序执行：

1. 前置检查：需要 bun 与 curl（bun --version、curl --version）。缺 bun 就按
   https://bun.sh/docs/installation 安装 bun；不要用 npm。
2. 安装（联网，不需要克隆仓库）：
   curl -fsSL https://raw.githubusercontent.com/xartifact/x-sage/main/scripts/install-cli.sh | bash
   需要可复现时固定 commit：
   curl -fsSL https://raw.githubusercontent.com/xartifact/x-sage/main/scripts/install-cli.sh \
     | X_SAGE_REF=<完整40位commit> bash
3. 让命令生效：把 ~/.local/bin 放在 PATH 最前（zsh 写 ~/.zshrc，bash 写 ~/.bashrc），重开 shell。
   然后执行 command -v -a x-sage，第一个必须是 ~/.local/bin/x-sage；
   若命中的是更靠前的旧入口（如 ~/.bun/bin/x-sage），删掉它或调整 PATH，不要动它指向的文件。
   确认 x-sage --version 打印 version + 40 位 commit，且不是 unknown。
4. 配置服务端：写 ~/.config/x-sage/config.toml
     server = "https://x-sage.ts.xartifact.dev"   # 该域名只在 tailnet 内可达
     token = "<write token>"                      # 仅写操作需要，读操作可省略
   优先级：--server/--token > X_SAGE_SERVER/X_SAGE_TOKEN > 配置文件。
5. 验证：x-sage validate --graph 应通过。报 cannot reach 表示不在 tailnet 或地址错误，
   不是服务异常；不要改代码去“修”它。
6. 汇报：安装器的 commit、x-sage --version、validate --graph 的结果。
   安装失败时贴安装器打印的最后 20 行（它会打印 nothing was installed），不要重试掩盖错误。
```

### 配置

```toml
# ~/.config/x-sage/config.toml（XDG_CONFIG_HOME 优先）
server = "https://x-sage.ts.xartifact.dev"
# 写操作才需要；读操作可以留空
token = "<write token>"
```

优先级：`--server`/`--token` > `X_SAGE_SERVER`/`X_SAGE_TOKEN` > 配置文件。

```bash
x-sage --version               # 本地输出 version + commit + ref，不访问服务端
x-sage validate --graph        # 验证连通与知识库完整性
x-sage activate decision       # 加载一个概念及其前置
```

## 从源码运行

```bash
bun install
bun run server                 # http://127.0.0.1:3001
bun run viz                    # 前端 dev server（代理 /api）
x-sage --server http://127.0.0.1:3001 activate decision
```

## 常用命令

| 命令 | 作用 |
|---|---|
| `status` | 显示服务健康和报告的存储权威 |
| `kb list` / `meta` | 列出可用知识库和读取知识库元数据 |
| `manifest` | 全局原子索引（AI 开卷第一步） |
| `search <kw>` / `activate <id>` / `edges <id> --dir in` / `path a b` | 检索与遍历 |
| `validate --graph` | 校验当前服务端数据与图完整性 |
| `concept body <id>` | 概念正文 + `revision` |
| `concept create <request.json\|->` | 通过 REST 创建概念，输入字段为 `frontmatter` 和 `body` |
| `refine-body <id> --file - --expected-revision <rev> --reason "…"` | 提交正文提案 |
| `refine-atom` / `propose-edge` | 提交 atom / 边提案 |
| `proposals list \| show <file> \| merge <file>` | 审阅与应用提案 |
| `frontier list \| add` | 未决概念 |
| `checkpoint create \| read \| save -` | 跨会话快照 |
| `graph generate --manifest` | 重建 `graph.json` 与 `MANIFEST.md` 投影 |
| `graph read\|export <path> [--semantic]` | 读取或导出作者图，指定选项可读取语义图 |
| `admin archive\|plan\|import\|backup\|restore` | 通过源码检出运行离线运维工具 |

生产 HTTPS 入口的 `status` 报告 `authority=sage-db`。概念与关系通过 REST 提交提案，
由审阅者应用，正文提案使用 `revision` 检测并发修改。Frontier 和检查点通过各自的 REST 命令写入。
用 `--kb <id>` 指定知识库。用 `proposals list --json` 获取可供脚本解析的列表。

私有 Rust 服务的 `native` 命令需要管理员提供的地址和角色凭据。公网检查点通过 `checkpoint read` 读取。
[私有 Rust 命令](docs/design/native-cli.md) · [离线旧库归档](docs/design/source-archive-v1.md)

## Skills

仓库发布三个 agent 技能，**由安装器与 CLI 从同一 commit 安装**，所以三者不会各说各话：

| 技能 | 面向 |
|---|---|
| `x-sage-kb` | 概念知识库的语义：分层、置信度、激活协议、写回提案 |
| `x-sage-cli` | CLI 的机械细节：连接解析、格式协商、退出码、命令分组、常见误用 |
| `x-sage` | 仓库开发：分层约束、双权威边界、语义不变量、验证门、部署 |

```bash
curl -fsSL https://raw.githubusercontent.com/xartifact/x-sage/main/scripts/install-cli.sh | bash
```

安装器没有 skill-only 模式：它总是同时装 CLI 和**全部**技能，这正是它们不漂移的原因。
`SKILL_NAMES` 是清单，`scripts/install-cli.test.ts` 会比对 `skills/` 下的实际目录——
新增技能却忘了加进清单，测试会失败，而不是让它永远到不了使用者的机器。

如果确实只要 Skill，用手工方式——不要单独 `curl` 一份 SKILL.md 覆盖旧目录，
那会既混版又丢掉你的修改。手工安装（仅在无法运行安装器时）必须自己固定 commit 并先备份：

```bash
COMMIT=<完整40位commit>
BACKUPS="$HOME/.local/lib/x-sage/skill-backups"
mkdir -p "$BACKUPS"
for skill in x-sage-kb x-sage-cli x-sage; do
  [ -d ~/.agents/skills/$skill ] && \
    mv ~/.agents/skills/$skill "$BACKUPS/$skill.backup-$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p ~/.agents/skills/$skill
  curl -fsSL "https://raw.githubusercontent.com/xartifact/x-sage/$COMMIT/skills/$skill/SKILL.md" \
    -o ~/.agents/skills/$skill/SKILL.md
done
```

## 文档

| 文档 | 内容 |
|---|---|
| [docs/architecture.md](docs/architecture.md) | 架构、概念分层、REST API、写入约束 |
| [docs/deployment.md](docs/deployment.md) | 镜像、CI、x99 上线、故障排查 |
| [docs/edge-semantics.md](docs/edge-semantics.md) | 边类型的关系代数 |
| [docs/concept-layers.md](docs/concept-layers.md) | L0–L3 判定标准 |
| [docs/architecture-review-case.md](docs/architecture-review-case.md) | 架构审查固定案例与期望检索结果 |

## 设计文档（自研知识图数据库 sage-db）

生产使用 Rust sage-db。系统契约从 [docs/design/system.md](docs/design/system.md) 开始。

| 文档 | 内容 |
|---|---|
| [docs/design/system.md](docs/design/system.md) | 自研范围、crate 边界、不变量、P0–P5 验收与容量基准 |
| [docs/design/data-model.md](docs/design/data-model.md) | 完整记录、身份与修订、证据生命周期、layer 与定义深度 |
| [docs/design/inference.md](docs/design/inference.md) | 最宽路径、提交前校验、按需缓存、证明与工作预算 |
| [docs/design/storage.md](docs/design/storage.md) | 自研事务段、CURRENT 提交、崩溃恢复、blobs、备份与 GC |
| [docs/design/query-dsl.md](docs/design/query-dsl.md) | 固定动词、结果完整性、确定性排序、流式与混合检索 |
| [docs/design/server.md](docs/design/server.md) | 请求隔离、持久提案、幂等、认证、背压与运维 |
| [docs/design/migration.md](docs/design/migration.md) | 全对象迁移、规则差异、切换状态机与反例验收 |
| [docs/design/adr-001-sage-db.md](docs/design/adr-001-sage-db.md) | 自研决策、旧草案修订追踪及 v1 延期范围 |
| [docs/design/axiomatics.md](docs/design/axiomatics.md) | 注解载体、封闭规则、未知语义、权威断言不可自动归约 |

### sage-db Rust workspace

P0 语义层已实现并通过验收：参考求值器（T4）与优化求值器（T5）均已交付实现。
以下描述的是**已实现的内存语义层**；持久化、服务与迁移（P1–P5）尚未开始。
workspace 位于 `sage-db/`，crate 统一 `sage-db-*` 前缀：

| crate | 职责 | 依赖 |
|---|---|---|
| `sage-db-types` | 身份、记录、规则模板、预算、基础图输入、结果与证明词汇 | 无第三方依赖 |
| `sage-db-infer` | 优化求值器（P0 已通过验收） | types；reference 仅 dev-dependency |
| `sage-db-reference` | 朴素参考求值器与差分 oracle（P0 已通过验收） | 仅 types |

`sage-db-reference` 不依赖 `sage-db-infer`：这是“两套独立算法”的结构保证，由
`scripts/ci.sh` 的 `cargo tree` 断言（reference 查 `normal,build,dev`；infer 查
`normal,build`；types 查 `normal,build,dev`），不是靠约定。

```bash
cd sage-db
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

工具链由 `sage-db/rust-toolchain.toml` 固定（1.98.1，含 rustfmt/clippy），不改动任何
全局 rustup 配置。根 `./scripts/ci.sh` 在 TS 门之后串行执行上述 Rust 门，并断言
`rustc --version` 与该 pin 一致。Rust 门是必过门：缺 `sage-db/Cargo.toml` 或
`sage-db/rust-toolchain.toml` 立即失败，不会跳过或静默“通过”。

## 验证

```bash
./scripts/ci.sh      # typecheck + 契约测试 + 全部测试 + KB 校验 + Rust 门
bun run typecheck
bun test
```

## 网页知识库维护

网页顶部可选择服务端注册的知识库；所有读取、提案、快照与写入均限定在所选库内。
图谱在前台每 3 秒刷新，窗口重新获得焦点时也刷新；网页写入成功后立即刷新。
后台同步失败会显示错误并保留已加载图谱，恢复连接后继续同步。切换库时丢弃旧请求结果。
这属于近实时轮询，不是服务端推送。

“维护知识库”提供新增概念、正文/摘要/关联提案、提案审阅合并、未决问题、会话快照、
搜索、路径查询、校验和图/索引重建。提案提交后仍待审，不会直接改变正式概念。
新增概念直接创建正式节点，校验 ID、元数据与关联；重复 ID 返回冲突。正文编辑保留版本基线。
写入凭据仅保留在当前面板内，关闭面板即丢弃，不写入浏览器持久存储。

服务默认使用仓库 `registry.json`，也可显式指定：

```bash
X_SAGE_REGISTRY=/data/registry.json X_SAGE_KB=/data/kb/default bun run server
```

注册表沿用 `knowledgeBases: [{ id, name, path }]`；`path` 相对注册表所在目录解析。
只设置 `X_SAGE_KB` 时保留旧的单库模式。Docker 使用多库时，需挂载注册表和其中引用的所有库，
并设置 `X_SAGE_REGISTRY`；仅替换前端文件不能让旧服务支持切库。注册表为空时网页显示空态。
新增库目前仍通过服务端注册表和 KB 目录配置，不提供网页创建/删除知识库。

原生（sage-db）模式同样支持多库，但登记方式不同：它不使用上面的注册表，而是一个
绝对路径的 catalog 文件（`X_SAGE_DB_CATALOG`），每个条目指向独立 sage-db 实例的
回环地址、KB UUID、凭据文件与投影目录。未设置时扁平的
`X_SAGE_DB_KB_UUID`/`X_SAGE_DB_KB_SLUG`/token 文件变量仍表示单库。
加库步骤见 [deploy/native-candidate/OPERATIONS.md](deploy/native-candidate/OPERATIONS.md)。

创建概念与提案合并共用 `.write.lock`。创建过程不会按锁年龄强行抢锁；异常退出后如遗留锁，
必须先确认没有活动写入再由运维清理。创建成功但派生图/索引更新失败时会返回提示，
可在网页执行“重建图与索引”；不要为此重复创建概念。

### 前端技术栈与组件规范

`apps/viz` 使用 React 19、TypeScript、Vite 6、Tailwind CSS 4、shadcn/ui（Radix）和 `cn`，
D3 7 继续负责图谱布局。shadcn 的官方 new-york-v4 组件源码位于 `src/components/ui/`，
配置位于 `components.json`；统一通过 `src/lib/utils.ts` 导出 `cn` 类名合并函数。
组件源码来源：https://ui.shadcn.com/r/styles/new-york-v4/ 。

视觉变量统一来自 `src/xartifact-tokens.css`，支持鸢尾紫、海洋蓝、松石绿、陶土橙四套配色，
以及浅色、深色、跟随系统。偏好保存在浏览器本地，凭据仍只保留于当前维护弹窗。

浏览页由概念目录、可自适应的图谱和上下文详情组成；Cmd/Ctrl+K 聚焦搜索。
详情的关系目标可直接跳转，编辑入口会带入当前概念。维护弹窗使用受控表单与未保存确认，
会话快照提供结构化编辑，不再要求手写 JSON。图谱在后台标签页也先绘制初始节点，
窄屏自动适应范围，避免等待动画帧后才出现内容。
