# 部署

生产由 Bun 容器提供 REST 和静态前端，独立的 Rust sage-db 服务负责知识库存储。
本地开发镜像包含 Markdown 示例库（`/app/kb`）。

## 本地

```bash
cp .env.example .env      # 按需改 HOST_PORT / IMAGE_TAG
docker compose up -d --build
curl localhost:3001/api/health
```

打开 <http://localhost:3001>。

客户端（CLI）不含任何 KB 数据，指向容器即可：

```bash
x-sage --server http://localhost:3001 activate decision
```

## 架构形态

标准 C/S + B/S：服务端是唯一读得到知识库的组件，CLI 与浏览器都是它的 REST 客户端。
生产的 Bun 网关提供 `/api/*` 与静态前端，通过私有回环地址访问 Rust 数据库。

一个网关可以同时托管多个知识库：每个库是独立的 sage-db 进程（独立根目录、
KB UUID、凭据表、投影目录和回环端口），网关按 `?kb=<id>` 路由；不带 `kb` 时用目录
文件里唯一标记 `isDefault` 的那一个，未知 id 返回 404 而不回退到其它库。
登记方式是绝对路径的 catalog 文件（`X_SAGE_DB_CATALOG`，Compose 用
`X_SAGE_BUN_CATALOG_FILE` 挂载），示例见
[`deploy/native-candidate/catalog.example.json`](../deploy/native-candidate/catalog.example.json)。
未设置 catalog 时，扁平的 `X_SAGE_DB_KB_UUID` / `X_SAGE_DB_KB_SLUG` / 各 token 文件变量
仍然只描述一个库，现有部署无需改动。`/api/health` 会按库报告
`knowledgeBases[].databaseReady`，任一库未就绪整体即 503。
新增库的完整步骤（第二个 Rust 实例、独立凭据、重启）见
[原生运行环境操作说明](../deploy/native-candidate/OPERATIONS.md)。

## 生产（x99）

生产由 x99 上的 `x-sage-bun-release.timer` 跟踪 GitHub `main`。旧版 GitHub
Actions 部署工作流保持停用。它使用的旧 Compose 路径已经退出生产。

发布脚本以生产运维用户的身份运行。从 GitHub 获取 `main` 的精确提交，运行仓库的
`scripts/ci.sh`，以短提交号构建 Linux 镜像，再从 `127.0.0.1:3301` 验证候选网关。
候选验证使用独立的投影目录。发布前后核对当前 Rust 数据库的读写就绪状态及其源摘要。
随后在现有生产 Compose 项目替换 Bun 服务，并核对公网首页、图谱与健康接口。
发布验证失败时恢复上一版 Bun 镜像与配置。Rust 进程和数据库目录继续由原有运维流程管理。

如果新提交的 `sage-db/` Git tree 改变，网关自动发布会停止在构建之前。
按[原生运行环境操作说明](../deploy/native-candidate/OPERATIONS.md)验收新的 Rust 发行物，
完成数据库版本验证后，再更新运维配置中的 `SAGE_RUST_TREE`。

在 x99 上把 [发布脚本](../deploy/native-candidate/release-bun.sh) 安装到
`~/.local/lib/x-sage-release/release-bun.sh`，并把配套的
[`.service`](../deploy/native-candidate/x-sage-bun-release.service) 和
[`.timer`](../deploy/native-candidate/x-sage-bun-release.timer) 放到 `~/.config/systemd/user/`。
在权限为 `0600` 的 `~/.config/x-sage/release.env` 中设置实际生产 Compose 目录
`SAGE_PROD_SLOT`、已验收的 `SAGE_RUST_TREE`（用对应提交的
`git rev-parse <commit>:sage-db` 获取）和[固定的协议生成工具](design/protocol-codegen.md)
`SAGE_DB_PROTOC`、`SAGE_DB_TS_PROTO_PLUGIN`。安装后执行：

```bash
systemctl --user daemon-reload
systemctl --user enable --now x-sage-bun-release.timer
systemctl --user start x-sage-bun-release.service
journalctl --user -u x-sage-bun-release.service
```

### 端口

生产网关监听 `127.0.0.1:3001`，候选网关使用 `127.0.0.1:3301`，
原生数据库服务仅监听 `127.0.0.1:3901`。

### 版本断言

`/api/health` 返回 `version` / `commitHash` / `buildRef`。网页顶栏显示运行版本与七位提交号。

```json
{"ok":true,"kb":"/app/kb/default","version":"0.1.0","commitHash":"abc1234","buildRef":"main"}
```

生产部署将其与当次构建的包版本、`main` 提交前七位和分支名比对。

这三个值跨四跳传递，改任何一处的名字都会静默退化为 `dev`/`unknown`：

```
build-args → Dockerfile ARG (base 阶段) → Dockerfile ENV → process.env
```

`scripts/ci-contract.test.ts` 断言了这条链路和 compose 不得覆盖它。

## 镜像构建的两个硬约束

**1. esbuild 在 QEMU 下确定性崩溃。** 实测在 arm64 主机上交叉构建 `linux/amd64`，
`vite build` 必崩（`panic: nil pointer dereference` / `The service was stopped`），反向亦然。
因此 CI 先在原生 runner 上构建 SPA 并作为 artifact 传递，镜像构建时用
`PREBUILT_VIZ=true` 复用，不走 buildx 内的 `vite build`。SPA 产物是纯 JS/CSS，跨架构一致。

**2. 不能裁剪 workspace 的 node_modules 布局。** bun 把第三方包放在
`/app/node_modules/.bun/`，各包的 `node_modules/<pkg>` 以相对软链指过去。只拷根目录会让
`apps/server/node_modules/hono` 变成悬空链接，容器启动即报 `Cannot find package`。

## 故障排查

```bash
journalctl --user -u x-sage-bun-release.service -n 50
docker logs --tail=50 x-sage-native-production-bun-1
docker inspect --format '{{.State.Health.Status}}' x-sage-native-production-bun-1
curl -fsS http://127.0.0.1:3001/api/health
```

| 现象 | 原因 |
|---|---|
| `Cannot find package 'hono'` | 镜像裁剪了 `apps/*/node_modules` |
| health 一直 `starting` | 端口不是容器内的 3000，或 `X_SAGE_KB` 指向不存在的路径 |
| 版本显示 `dev`/`unknown` | build-args 与 Dockerfile ARG/ENV 名字不一致，或 compose 覆盖了它们 |
| 部署后仍是旧版本 | compose 的 image 标签硬编码，`docker pull` 拉了但没被使用 |
| 部署日志出现 `open /opt/xartifact/x-sage/.env: permission denied` | `.env` 是 `600 binzhan`，runner 用户 `github-actions` 读不到。必须是 `640` 且属组 `github-actions` |
| 页面空白且 `/api/viz` 报错 | KB 未打进镜像：`COPY --from=builder /app/kb ./kb` 缺失 |

### 概念数量对不上时

先看服务端，再看前端。`/api/viz` 的 `meta` 给出真值：

```bash
curl -s https://x-sage.ts.xartifact.dev/api/viz | jq '.meta'
# {"conceptCount":41,...,"layerCounts":{"L0":4,"L1":5,"L2":11,"L3":21}}
```

若 `conceptCount` 正确而页面只显示少量节点，问题在筛选：可视化默认按 `LAYERS`
渲染全部层级，筛选面板每层都显示对应数量。历史上默认只勾选 L0/L1，导致新概念
（几乎都落在 L2/L3）看起来从未上线。

### checkpoint 恢复失败（`StateDigestMismatch`）

生产 root 打不开，日志是：

```
sage-db-server: store reopen refused: Corrupt(StateDigestMismatch)
```

含义窄且明确：**重放链是好的，恢复出的记录集与 manifest 发布的 `state_digest` 不符。**
不要先怀疑数据损坏，也不要清空 checkpoint 了事——清空只是让每次重启退回 27 s 全量重放，
把缺陷藏起来。

#### 为什么这个检查容易漏

打开时有两道独立的检查，只有第二道会真的失败：

| 检查 | 位置 | 比什么 | 能否发现坏投影 |
|---|---|---|---|
| 选择 | `checkpoint::select` | checkpoint **自己记录的** 4 个 digest vs 该版本 manifest | 不能。写入时记录的 digest 就是写入时的真相 |
| 重放校验 | `handle::replay_collecting` | 从**恢复出的记录**重算 `state_digest` vs manifest | 能。这正是失败的地方 |

所以「`select` 选中了、`digestMatches` 却是 false」是合法且常见的状态。逐 kind 对比必须比
**恢复集 vs 重放集**，而重放集要单独取——比两遍同一条代码路径只会恒等，白跑。

#### 三个诊断命令

都在 `sage-db-admin` 里（`sage-db/crates/migrate/src/bin/sage-db-admin.rs`）。
**全部只读，先在生产 root 的副本上跑**：

```bash
S=$HOME/.local/share/x-sage-release-candidates/prod-YYYYMMDD-XXXX
T=$HOME/diag && rm -rf "$T" && mkdir -p "$T" && cp -a "$S/native-state-root" "$T/root"
```

**1. `diagnose-projection ROOT`** — 逐条 diff，不需要磁盘上有 checkpoint

在内存里构造「当前 fold 会产出的投影」，走真实 codec 编解码，再和重放集逐条比较：

```bash
sage-db-admin diagnose-projection "$T/root"
# {"differences":0}
```

零差异说明 `record_image` → `project_event` 对真实数据保真，问题不在编码器。
有差异时每行输出一条 `{kind, keyHex, chainBodyLen, projectionBodyLen, chainRevision, projectionRevision}`。

**2. `publish-checkpoint ROOT`** — 决定性一步：恢复集摘要 vs manifest 摘要

在副本上按提交的方式发布一个投影，然后**像 open 一样重开**，把两侧摘要都打出来：

```bash
sage-db-admin publish-checkpoint "$T/root" | tail -1 | jq
```

```json
{
  "mode": "projection", "version": 1080, "entries": 1626,
  "candidates": 2, "discarded": 0,
  "metadataRevision": 4, "rulesRevision": 1,
  "restoredStateDigest": "e86987ea...",
  "publishedStateDigest": "e86987ea...",
  "chainStateDigest":    "e86987ea...",
  "digestMatches": true,
  "chainMatches": true
}
```

三个字段的判读：

| 字段 | 含义 |
|---|---|
| `digestMatches` | 恢复集 vs **checkpoint 记录的** digest。false = 恢复出的字节不对 |
| `chainMatches` | 恢复集 vs **全量重放算出的** digest。false = 两侧投影规则不同 |
| `restoredStateDigest` / `chainStateDigest` | 两者都是 `66478f…` 与 `8b3c29…` 这种不同值时，即为缺陷现场 |

**3. 逐 kind 定位到具体记录族**

上面命令的另外两个字段就是二分工具——按 `StateKind` 分别算摘要：

```bash
sage-db-admin publish-checkpoint "$T/root" | tail -1 > /tmp/d.json
jq -c '.byKind'      /tmp/d.json   # 恢复集
jq -c '.chainByKind' /tmp/d.json   # 重放集
```

```json
[{"kind":1,"restored":247,"restoredDigest":"abfc757e…"},
 {"kind":2,"restored":891,"restoredDigest":"bb299f59…"},
 {"kind":7,"restored":445,"restoredDigest":"6f0be131…"},
 {"kind":8,"restored":30, "restoredDigest":"54e254f9…"},
 {"kind":9,"restored":10, "restoredDigest":"080b6cbf…"},
 {"kind":12,"restored":1, "restoredDigest":"a4b4fced…"},
 {"kind":13,"restored":1, "restoredDigest":"361a5de4…"}]
```

`chainByKind` 的形状相同（键是 `chain` / `chainDigest`）。两侧同 `kind` 对齐后，
上面这组对应的是 v1074 的缺陷现场：**只有 kind 12 不相等**——
重放侧是 `25144c1e…`，恢复侧是 `a4b4fced…`，其余 6 族逐一相同。

`kind` 编号（`persist.rs` 的 `StateKind`）：

| kind | 记录族 | kind | 记录族 |
|---|---|---|---|
| 1 | Term | 8 | FrontierEntry |
| 2 | Assertion | 9 | SessionCheckpoint |
| 3 | Claim | 10 | Asset |
| 4 | Evidence | 11 | Model |
| 5 | EvidenceLink | 12 | **KbMetadata**（单例） |
| 6 | Vector | 13 | **RuleConfig**（单例） |
| 7 | Proposal | | |

把两侧同 `kind` 的行对齐，唯一不相等的那个就是缺陷族。单例（12/13）两个编号各自只有 1 条，
命中即定位到具体函数。

#### 已知案例：kind 12，`KbMetadata` rev 4

2026-12 的生产故障正是这样定出来的：kind 1/2/7/8/9/13 逐一相等，只有 kind 12 不同。

根因是**单例 body 的构造规则在两侧不一致**：

| 侧 | 调用 | 保留字段 |
|---|---|---|
| 重放 | `project_event` → `canonical_body(tag, None)` | 全部，只剔 tag 1 和 13 |
| 恢复 | `metadata_entry` → `singleton_body(…, GENESIS_KB_TAGS)` | 只剩 Genesis 白名单 |

`metadata_revision = 4` 走的是 rev > 1 的 `singleton_body` 路径，白名单把 `recorded_by`、
`actor_origin`、`updated_at`、`legacy_frontier_ref` 全部丢弃，body 字节不同 → 摘要不同。
`RuleConfig` 是同一处代码，只是它的 `rules_revision = 1`，走手写的 genesis 路径，恰好没触发。

状态体只有一个定义——「完整 after-image 减 tag 1 和 13」——白名单是与之冲突的第二个意见。
`singleton_body` 已去掉 `allowed` 参数，回归测试
`checkpoint::singleton_body_tests::an_updated_metadata_body_matches_its_replayed_projection`
直接断言 `metadata_entry` 与 `project_event` 的 body 字节相等。

**判据速记**：`metadataRevision` / `rulesRevision` 大于 1，又出现 kind 12 或 13 不符，
就是这个缺陷的形状。

#### 修完之后必须验证的三件事

在副本上，缺一不可：

```bash
# 1. 摘要两侧一致
sage-db-admin publish-checkpoint "$T/root" | tail -1 | jq '{digestMatches,chainMatches}'
# {"digestMatches":true,"chainMatches":true}

# 2. 重启真的加速（应 < 1 s，而非 27 s 重放）
# 3. 数据完好
curl -s https://x-sage.ts.xartifact.dev/api/validate?graph=true | jq '{total,failed,valid}'
```

第 2 项是部署的全部意义：checkpoint 存在但未被选中时，启动仍然是 27 s，而
`candidates`/`discarded` 会直接告诉你选没选中。只改代码不看这个数字，等于没验证。

#### 部署时的两个坑

生产单元 `ExecStartPre` 会跑 `sha256sum --check --strict $S/server.sha256`，它有两个前提：

- 校验文件里必须是**绝对路径**。写成 `sage-db-server` 会报
  `No such file or directory`，因为 `ExecStartPre` 不在 `$S` 下执行。
  生成方式：`sha256sum $S/sage-db-server > $S/server.sha256`
- 换二进制后必须**同时**重写 `server.sha256`，否则服务起不来。

`SAGE_DB_SOURCE_IDENTITY` 是 `option_env!` 编译期常量。cargo 不会因环境变量变化重编，
改它要先 `touch crates/server/src/main.rs` 再构建，否则二进制里烧的是旧值，启动时报
`build with SAGE_DB_SOURCE_IDENTITY set to the source manifest digest`。

sage-db 起来后 Bun 容器可能仍在重启循环（它在 sage-db 就绪前探测 `127.0.0.1:3901` 失败，
而 `unless-stopped` 会一直重试）。确认宿主 `curl 127.0.0.1:3901/api/health` 通之后
`docker restart x-sage-native-production-bun-1` 即可。
