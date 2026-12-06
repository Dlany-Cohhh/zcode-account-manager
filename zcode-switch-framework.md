# zcode-switch 实施框架（基于本机实证，2026-12-04）

> 本文是唯一实施依据。`zcode-merge-plan.md` / `zcode-tauri-plan.md` / `zcode-ui-design.md` 中与之冲突的假设以本文为准（修正点见 §1）。
> 所有"实证"条目均来自对本机文件、进程、网络接口的直接验证，不是推测。

## 0. 目标

按 `zcode-ui-design.md` 的交互与视觉规范，实现一个 Windows 桌面应用（Tauri 2 + Vue 3 + Rust）：

1. 多账号快照管理 + 热切换（继承 zcode-buddy v0.7.1 全部核心能力）
2. 直连 billing 的实时额度看板 + 每日聚合 + 可撑天数预测 + 低额度通知
3. 集成本机 zcode2api 网关（状态/健康/账号同步/IDE 接入/日志）
4. .zbak 加密备份**只导出**（按用户决定，2026-12-05 起不再提供导入入口）+ buddy 旧数据一次性导入

## 1. 实证事实与对原计划的修正

| 项 | 原计划假设 | 本机实证 | 影响 |
|---|---|---|---|
| 网关项目 | D3-vin/Zcode2Api v1.1.2，**Educational Use License** | **7sen1ot/zcode2api v1.6.6，Apache-2.0**（CHANGELOG/LICENSE 实证） | 许可证隔离风险消失；MIT 应用 + Apache-2.0 sidecar 合法共存 |
| 网关端口 | 3101 | **web 6789（控制台）/ gateway 6780（/v1）**，`data/ports.json` 动态记录 | 集成层以 ports.json 为准，不写死端口 |
| 网关鉴权 | `.env` AUTH_TOKEN + GATEWAY_KEY | **`data/admin-password.txt` 管理密码 → `POST /api/auth/login` 得 Bearer token；/v1 用控制台创建的网关密钥** | 设置页存管理密码 + 网关密钥两类 |
| 网关账号入库 | `POST /api/accounts/add` 推 JWT | **`POST /api/accounts/import-local`（空 body）由网关自读本机凭据**；OAuth 流程走 `/api/accounts/oauth/*` | "推送当前账号到网关"=调 import-local；逐账号推送 v1.6.6 不支持（已移除注册机导入），UI 需如实说明 |
| 网关健康检查 | `/api/health` 需登录 | **`GET /healthz` 免登录**，返回 `{ok,version,scope,...}` | 状态轮询无需密码 |
| 客户端登录态 | credentials.json + config.json 两份 | **config.json 已不存在**（4.1.2）；provider 配置移入 provider_config.json，其 apiKey 是短 key 非 JWT | 快照 = credentials.json 单文件（config.json 可选）；指纹/额度 token 只从 credentials.json 取 |
| 凭据加密 | enc:v1，密钥 = sha256(fallback 字符串) | **全部 8 个值已迁移为 enc:v2:os:**（OS 钥匙串）；enc:v1 仅作旧快照兼容 | v1/v2 双解密器；v2:os 走 Windows 凭据管理器（下节） |
| 客户端版本 | 3.14.4（buddy 写死） | **4.1.2**（日志 `app_version=4.1.2`） | 设为设置项，默认值随 ZCode.exe FileVersion 读取 |
| 额度模型名 | GLM-5.3 / GLM-5.3-Flash | **GLM-5.4**（balance 实测 show_name） | 模型卡动态渲染，不写死 |
| buddy 快照数据 | — | `%APPDATA%\zcode-buddy\accounts\` 为空（未用过） | 导入器实现但首用即空态 |
| 网关运行方式 | buddy 拉子进程 | 本机由**计划任务/launcher 独立拉起**（会话中途观测到其崩溃退出） | 必须支持「接管已运行实例」+「拉起自有实例」双模式 + 崩溃检测 |

### 1.1 凭据解密矩阵（全部实证；格式以 ZCode 4.1.2 自身代码为准）

值格式：`enc:v2:<source>:<keyFingerprint>:<nonce_b64url>.<tag_b64url>.<cipher_b64url>`

- `source` ∈ `os` | `env`；`keyFingerprint` = `sha256(key)` 的 hex **前 24 位**（小写）
- ZCode 解密时把 `enc:v2:` 之后按 `:` 拆成**恰好 3 段**，第 2 段必须匹配 `/^[a-f0-9]{24}$/` 且等于当前密钥的指纹，
  否则抛 `ZCODE_CREDENTIAL_DECRYPT_FAILED`；host 读到这个错会判定「OAuth 会话损坏」并**清空全部会话键**
  （`clearCorruptOAuthSession`）——这就是「切换后被登出」的机制。
  ⚠ 早期 zs-core 的 `encrypt_v2_os` 漏写指纹段（写成 `enc:v2:os:<n>.<t>.<c>`），网关导入的账号因此必被拒；现已在切换前自动修复
- 明文与 `enc:v1:` 走 legacy 解密器：明文原样放行，`enc:v1:` 用候选密钥逐个试；读到后 ZCode 自动迁移成 `enc:v2:os`
  （参考项目 wjsqqj/zcode-switch 写明文登录态靠的就是这条迁移路径）
- 以 `enc:` 开头但哪种都不是的值 → ZCode 直接判损坏

| 前缀 | 密钥来源 | 算法 |
|---|---|---|
| `enc:v1:` | sha256(`zcode-credential-fallback:<platform>:<homedir>:<username>`)，或 `ZCODE_CREDENTIAL_SECRET` env | AES-256-GCM，nonce 12B + tag 16B，`<nonce>.<tag>.<cipher>` 三段 base64url |
| `enc:v2:os:` | Windows 凭据管理器：TargetName = **`<sha256hex(credentials.json 绝对路径)>.ZCode Credential Encryption`**（反斜杠路径、区分大小写；cmdkey 实证 + 哈希碰撞验证 MATCH）；blob 为 43 字符 base64url → 32 字节密钥 | 同上 |
| `enc:v2:env:` | `ZCODE_CREDENTIAL_SECRET` env 或 credentials.json 同目录 `credential-secret` 文件（32–4096 字节） | 同上 |

`credential-source`（与 credentials.json 同目录）：内容**必须恰为 `os` + 换行**（3 字节 `6f 73 0a`），
ZCode 精确比较、不 trim；不符则取主密钥时抛 `CREDENTIAL_SECURE_STORAGE_UNAVAILABLE`。

Rust 端用 `windows-sys` 的 `CredReadW`（CRED_TYPE_GENERIC）读钥匙串，不再引入 Node。

#### 1.1.1 ZCode 冷启动对登录态的验收（host `restoreCachedSessionState`）

切换 = 把快照写进 credentials.json 再让 ZCode 读，所以要按它的判定逐项满足（`session::check_session` 逐条复刻）：

1. **会话键全部可解密**：`oauth:active_provider`、`oauth:session_revision`、`zcodejwttoken`、`oauth:linked_bigmodel`、
   `oauth:<p>:access_token` / `:refresh_token` / `:user_info`——任一解不开即清空整个会话
2. `oauth:active_provider` 必须是已启用 adapter 的 provider（本机实证 `zai`、`bigmodel`；常量另见 `zai_cn`）
3. `oauth:<p>:user_info` 必须解析得出资料：`id` / `username` / `displayName` 三者都是字符串；
   zai 系另接受上游原始资料 `{user_id, name, email, avatar}`（ZCode 自己给 zai 账号存的就是这种）
4. zai 系必须有 `zcodejwttoken`；`zcodejwttoken` 与 `oauth:<p>:access_token` 若是带 `exp` 的 JWT，
   `now + 30s >= exp` 即判过期并清会话（没有 `exp` 视为未知，不拦）
5. `oauth:session_revision`：ZCode 每次提交会话都新生成的随机 uuid，只用于并发变更检测——
   切换时应换新的，不要让多个账号共用同一个值

### 1.2 billing 接口（直连，实证）

```
GET https://zcode.z.ai/api/v1/zcode-plan/billing/current?app_version=<ver>
GET https://zcode.z.ai/api/v1/zcode-plan/billing/balance?app_version=<ver>
Authorization: Bearer <token>          # token 候选：zcodejwttoken → oauth:<active>:access_token
```

身份头（buddy quota.js 复刻，缺 X-Device-Mid 时 balance 返回 400）：`http-referer / user-agent: ZCode/<ver> / x-zcode-app-version / x-title: Z Code@electron / x-platform / x-client-language / x-client-timezone / x-os-category / x-os-version / x-request-id(uuid) / x-device-mid(来自 telemetry-state.json)`。

balance 响应（实测字段）：`balances[]{entitlement_id, show_name, total_units, used_units, remaining_units, available_units, period_start, period_end, expires_at}`、`payload.data.plans[]{user_plan_id, plan_id, name, status, starts_at, ends_at, entitlements[]}`。日志兑底：`~/.zcode/v2/logs/YYYY-MM-DD.log` 中 `billing/balance 请求完成 {` 标记后括号配对取 JSON（buddy 同款算法）。

## 2. 技术栈与仓库布局

```
zcode-switch/
├─ Cargo.toml                # workspace: crates/zs-core + src-tauri
├─ crates/zs-core/           # 全部业务逻辑（纯库 + CLI bin），不依赖 tauri
│  ├─ src/{lib,error,paths,crypto,fingerprint,quota,store,settings,switcher,autologin,gateway,predict}.rs
│  ├─ src/{claim,risk,activity,diag,session,gatewayimport,gatewaydb,trayicon,autostart,shellopen,procutil}.rs
│  └─ src/bin/                # headless CLI：20 个子命令；全局 --lang zh|en / --json
│     ├─ zs-cli.rs
│     └─ zs-cli/text.rs      # CLI 文案表（中文字面量 → en），单测强制同步
├─ src-tauri/                # Tauri 2 外壳：commands/events/tray/scheduler/窗口，薄层
├─ ui/                       # Vue 3 + Vite + Pinia + vue-router（npm，不引 UI 框架）
└─ docs 与计划文档（保留在根目录）
```

分层约束（沿用 tauri-plan §2）：视图层只发意图不碰 I/O；zs-core 内部分 platform/领域/应用三段但同 crate 编译（v0.1 不拆 crate，用模块边界 + 测试隔离）；sidecar 二进制不进仓库，用户指定路径或自动探测本机安装。

**工具链**：cargo + npm（本机 npm 10.9.9；pnpm 未装，功能等价，文档沿用原计划表述但以 npm 为准）。

## 3. 数据模型与存储（对 tauri-plan 的偏离声明）

**v0.1 全部用原子 JSON 文件，不引入 SQLite**：

| 文件 | 内容 | 来源 |
|---|---|---|
| `%APPDATA%\zcode-switch\accounts\<shortId>.json` | 账号快照（字段与 buddy store.js 完全一致） | 兼容 buddy 导入/导出 |
| `...\daily.json` | 120 天每日聚合 `{version, days:{date:{accounts:{id:{total,models}}, total}}}` | 与 buddy 同构 |
| `...\settings.json` | 设置（版本化 + 原子写） | — |
| `...\.last\credentials.json(+config.json)` | 切换前备份 | buddy 同款回滚 |
| buddy 数据目录（只读） | 导入器逐文件复制快照 | 一次性 |

理由：buddy 的 zbak/快照/聚合格式直接复用，省掉 schema 与迁移器；单用户 120 天数据量 <1MB，SQLite 收益为零。若未来做网关侧历史聚合再上 SQLite。

## 4. 命令与事件契约（Tauri，v0.1 实现范围加 ★）

```
★ accounts_list / account_capture(name?) / account_rename(id,name) / account_remove(id)
★ account_switch(id, mode: hot|full)   # env ZCODE_SWITCH_DISABLE_SWITCH=1 时拒绝（测试护栏）
★ account_rollback / login_state_fingerprint
★ quota_refresh(ids?) / quota_overview  # 一次调度全部账号（并发 2 + 账号间 800ms 间隔）
★ usage_daily(days) / predict_days(id)
★ gateway_status / gateway_healthz / gateway_login(password) / gateway_import_local
★ gateway_accounts / gateway_usage(hours) / gateway_keys / gateway_key_create / gateway_key_delete
★ settings_get / settings_update(patch)
★ backup_export(ids?, path, passphrase) / backup_pick_path(defaultName?) / buddy_import
★ zcode_pick_path / zcode_set_path(path) / launch_zcode
★ activity_list / activity_tip_clear / diag_version_check(force?) / diag_export
★ zcode_client_info / open_data_dir / open_dashboard
```

预测口径（`predict_days(id)`，2026-12-05 更正）：**该账号**剩余额度 ÷ **该账号**最近 7 个有消耗的**完整天**的日均。
分子分母必须是同一个账号（此前分母误用全部账号合计）；当天还没过完，用量只是零头，不计入；
一个完整天都没有时不给结果，界面提示「攒满一个完整天的用量后显示」。

事件：`quota:updated{accountId}`、`account:switched{id}`、`gateway:status{running,version,ports}`，
以及 `activity:new{tip,count}`、`activity:open`、`claim:auto{account,plan,planId,accountId}`。前端 Pinia 订阅增量合并。

后台任务：tokio 轮询（默认 5 分钟，settings 可改）；代际号丢弃过期结果（Tauri 层）。

### 4.1 当前实现补充（2026-12-05）

**CLI**：`zs-cli` 共 20 个子命令——`status / list / capture / use / quota / claim-preview / rename / delete / rollback / kill / launch / behavior / setpath / diagnose / backup-export / buddy-import / gateway-status / gateway-accounts / gateway-import-local / gateway-adopt`。全局 `--lang zh|en`（默认 zh，可用 `ZS_CLI_LANG`）只翻 CLI 自己的标签、表头、帮助；zs-core 库返回的错误信息仍是中文。`--json` 成功 `{ok:true,…}`、失败 `{ok:false,error}` 且退出码 1。`use --full` 在 ZCode 运行中需要 `--force`。CLI 文案必须由 `src/bin/zs-cli/text.rs` 的 `EN` 表登记，细节见 `AGENTS.md`「CLI 文案」。

**settings 新增三项**（均默认 `false`，`camelCase`）：`activityProbe`（后台活动探测）、`autoClaim`（探测到已开始未领取活动就自动领取）、`claimAtEffective`（只在权益生效时间到后领取；两者都开时 `autoClaim` 优先）。`language` 只管界面 / 托盘，CLI 语言由 `--lang` 单独决定。另 `gateway.syncOnSwitch`（默认 `true`）：切换/回滚成功后后台调 `import-local`，把当前登录态导入网关账号池（网关在运行才生效；成功发 `gateway:synced`，失败发 `gateway:sync-failed`）。

**新模块**：`crates/zs-core/src/activity.rs`（探测 / 领取的纯策略与可落盘状态）、`crates/zs-core/src/diag.rs`（版本诊断与导出脱敏）、`crates/zs-core/src/bin/zs-cli/text.rs`（CLI 文案表）、`src-tauri/src/scheduler.rs`（定时、请求、事件广播）。节奏常量以 `activity.rs` 顶部为准。

**新增命令**：`activity_list` / `activity_tip_clear`、`diag_version_check(force?)` / `diag_export`、`backup_pick_path(defaultName?)` / `backup_export(ids?, path, passphrase)`、`zcode_pick_path` / `zcode_set_path(path)` / `launch_zcode`。领取一组见第十五章，网关新增 `gateway_restart` / `gateway_db_snapshot` / `gateway_models` / `gateway_oauth_login`。

**新增事件**：`activity:new{tip,count}`（发现新活动）、`activity:open`（托盘入口点击）、`claim:auto{account,plan,planId,accountId}`（自动领取已发起）、`gateway:synced{accountId,imported}`（当前登录态已导入网关池，账号卡片据此标状态）、`gateway:sync-failed{message}`（切换后同步网关失败）。托盘原生 UI 拿不到前端响应式语言，改语言后必须调 `tray_refresh_language` 重建菜单。

**备份口径变更**：`.zbak` 只导出、不导入；`crypto::zbak_import` 降为 `pub(crate)`，仅保留测试调用来验证导出格式仍被 buddy 识别。导出可选 `ids` 按单个账号导出，路径走系统「另存为」。

**浏览器登录 vs 显式网关导入**：`gateway_oauth_login` 在授权前记录网关账号池的 `label -> enc_tokens` 指纹，授权后只导入新增 / 令牌变化的账号，本地已删的账号不会因网关里仍有记录而被同步回来。实现见 `gatewayimport.rs` 的 `gateway_token_snapshot` / `changed_labels` / `import_changed_since`；显式 `gateway_import_accounts` / `zs-cli gateway-adopt` 仍是全量导入。授权前后读快照失败时退回全量导入，避免登录后没账号。

## 5. 网关集成面（v1.6.6 实测）

| 用途 | 调用 |
|---|---|
| 状态/版本 | `GET /healthz`（免登录，web/gateway 两端口均试）+ `data/ports.json`（pid/gateway_port/web_port/updated_at） |
| 控制台会话 | `POST /api/auth/login {password}` → `{token}`；后续 `Authorization: Bearer` |
| 网关池列表 | `GET /api/accounts` → `[{id,status,label,family,platform_name,remaining,group_id,customer_id,card_expires_at,last_error,...}]` |
| 推送当前登录 | `POST /api/accounts/import-local {}` → `{ok,imported}` |
| 用量 | `GET /api/usage/stats?hours=N`、`GET /api/dashboard?hours=N` |
| 密钥 | `GET /api/keys` / `POST /api/keys` / `DELETE /api/keys/{id}` |
| 设置 | `GET /api/settings` / `PUT /api/settings` |
| IDE 接入 | OpenAI: `http://127.0.0.1:<gw>/v1`；Anthropic: `http://127.0.0.1:<gw>`；Key=控制台创建的网关密钥 |

**401 语义分离**：`/api/*` 管理 API 的 401 = 控制台会话过期 → `GatewayUnauthorized`（命令层重登录重试一次）；`/v1/*` Bearer 的 401/403 = 网关密钥无效 → `GatewayKeyInvalid(String)`，透出网关真实消息（实证 `{"error":{"code":"invalid_api_key","message":"无效密钥","type":"authentication_error"}}`）。两者不能混用，否则密钥无效会误报「会话过期」。

接管逻辑：读 ports.json → 进程存活？（pid 反查 exe 路径）→ /healthz 通过即「已接管」；否则按设置里 sidecar 路径 spawn `zcode2api.exe --root <dir>`，轮询 ports.json + /healthz 就绪（≤15s）。崩溃自动重启（指数退避，最多 5 次）。

### 5.1 账号与网关统一口径（2026-12-06，Milestone 1）

为消除「ZCode 实时登录态 / 本地快照 / 网关池」三份真相割裂，并为后续内嵌 Rust 网关（`BuiltinProxyBackend`）留出平滑演进边界，新增统一聚合层与持久化辅助缓存：

- **规范主键**：以 `user_id` 为唯一主键（`canonicalId`）；网关侧无法解析 `user_id` 时退回 `gw:<gateway_id>`。
- **统一模型（`crates/zs-core/src/unified.rs`）**：`UnifiedAccount` 对外 camelCase，汇总：
  - `local`：`{ exists, shortId, isLive, source, zcodeReady, zcodeIssues[], updatedAt }`（内置 `session::check_session` 预检）；
  - `gateway`：`{ inPool, gatewayId, label, status, hasJwt, lastError, lastUsedAt, ignored, balances[] }`；
  - `quota`：本地 billing 优先，缺失时回退网关 `last_balance` 并标明来源（`local | gateway`）。
- **无凭据映射索引（`%APPDATA%\zcode-switch\gateway-links.json`）**：仅存 `{ gatewayId, label, userId, shortId, updatedAt }`，**绝不存 Token 或密文**；每次从网关导入或扫描映射时更新，彻底替代重启即失忆的内存态 `gatewaySync`。
- **project-key 持久化缓存（`%APPDATA%\zcode-switch\project-keys.json`）**：按 `user_id` 缓存历史见过的 `project-key-location:v1:...` 键值对（在 `capture_current` 与切换前自动沉淀），`gatewayimport` 优先查当前 `credentials.json`，缺失时回退该缓存，解决历史账号从网关导入被跳过的问题。
- **可插拔网关后端（`GatewayBackend` trait）**：当前实现 `ExternalSidecarBackend`（封装现有 `zcode2api` sidecar），后续无缝扩展 `BuiltinProxyBackend`。
- **设置项补充**：`gateway.ignoredAccountIds: string[]`（默认空，软隐藏网关库里残留的历史账号，不改写外部网关库）。
- **新增命令**：`unified_accounts_list`（返回统一账号列表与汇总统计）、`gateway_ignore_account(gatewayId, ignored)`。

### 5.2 内置 Rust 网关口径（2026-12-06，Milestone 2 + 3）

在 `crates/zs-core/src/proxy.rs` 内嵌回环 HTTP/1.1 代理网关（`BuiltinProxy`），与 `Store` 共享唯一账号源，彻底消除外部进程、双数据库与管理密码：

- **引擎与路由设置**（`settings.gateway`）：
  - `engine`: `"builtin" | "external"`（默认 `"external"` 平滑兼容，可随时一键切换为 `"builtin"`）；
  - `routingMode`: `"smartPool" | "followCurrent"`（默认 `"smartPool"`：按剩余额度降序自动轮询，429 自动冷却并故障转移；`followCurrent` 永远走 ZCode 当前活跃账号）；
  - `builtinPort`: 默认 `6780`（与既有 IDE 配置无缝兼容）；
  - `upstreamBaseUrl`: 默认 `https://zcode.z.ai/api/paas/v4`（可覆盖，用于自测或上游路径变化）。
- **协议面**：
  - `GET /healthz`（免鉴权）；
  - `GET /v1/models`（Bearer / `x-api-key`）；
  - `POST /v1/chat/completions`（OpenAI 兼容，支持非流式与 SSE `chunked` 流式透传）；
  - `POST /v1/messages`（Anthropic Claude Code 兼容，自动与上游 OpenAI 协议互转，支持非流式与 Anthropic SSE 事件流）。
- **本地密钥与用量账本**：
  - `%APPDATA%\zcode-switch\builtin-keys.json`：仅存 `sha256(secret)` 与前缀，创建时一次性返回明文 `zs-...`；
  - `%APPDATA%\zcode-switch\builtin-usage.json`：按小时 + 按账号记录代理请求数、成功率与输入/输出 Token，与 `Usage.vue` / `Gateway.vue` 统一展示。

## 6. 切换安全模型（buddy 语义 + 新护栏）

1. 快照完整性：credentials.json 必需；config.json 不存在则写 null 并跳过该文件（4.1.2 布局）。
2. 原子写：`.buddy.tmp` 风格 tmp+rename；切换前整目录备份到 `.last/`；写失败自动回滚。
3. 热切换：枚举命令行含 `.cjs app-server` 的 ZCode.exe 子进程 → taskkill /F /T → 等 700ms → 写登录态 → 轮询 respawn（8s）。枚举失败/无 agent 时回退完整切换（kill 全部 ZCode.exe + 重启）。
4. **护栏**：`ZCODE_SWITCH_DISABLE_SWITCH=1` 环境变量下所有切换/回滚命令直接报错——用于 CI 与"在 ZCode agent 会话里运行 CLI"的场景，防止自杀式切换。
5. tasklist/taskkill/powershell 全部带超时（buddy 踩过的 WMI 挂起坑），Rust 侧 tokio timeout 5s。

## 7. 里程碑与本次交付

| 阶段 | 内容 | 本次 |
|---|---|---|
| M0 框架 | workspace + core 全模块 + 测试 | ✅ |
| M1 垂直切片 | CLI 实机只读验证（解密真实登录态→指纹→billing 查询） | ✅ |
| M2 外壳 | Tauri commands/events + Vue 六页 UI 按设计规范 | ✅（托盘/全局快捷键/通知留 M3） |
| M3 系统集成 | 托盘、快捷键、低额度通知、自动更新 | 后续 |
| M4 网关深度 | sidecar 自动下载/校验、双向同步增强、日志推送 | 后续（导入/状态/用量已具备） |

风险对齐 tauri-plan §10，新增两条实证修正：enc:v2:os 解密已实证可行（本机实测 MATCH）；网关许可证已从 Educational 放宽为 Apache-2.0，随附 LICENSE 分发即可。
