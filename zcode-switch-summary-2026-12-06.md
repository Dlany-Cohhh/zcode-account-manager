# zcode-switch 项目总览：架构设计、功能与实现记录

> 版本：2026-12-06 · 代码基线：`cargo test --workspace` zs-core 190 passed / 5 ignored、zs-cli 10 passed
> 本文是面向「读一遍就能理解这个软件是什么、怎么做的、做到哪一步」的完整说明。
> 事实依据：项目源码 + `zcode-switch-framework.md`（实证版）+ `PROGRESS.md`（逐轮记录）。文中不含任何真实邮箱、账号名、Token 或密钥。

---

## 0. 一页速览

| 项 | 内容 |
|---|---|
| 软件名 | **zcode-switch** |
| 形态 | Windows 桌面应用（无边框单窗口 + 系统托盘 + 开机自启） |
| 解决的问题 | ZCode 多账号登录态的保存、切换、额度监控，以及与本机 zcode2api 网关的联动 |
| 技术栈 | Tauri 2（Rust 外壳）+ Vue 3 / Vite / Pinia / vue-router（前端）+ Rust（业务核心） |
| 代码规模 | 约 **20,300 行**源码；`zs-core` 24 个模块 + 2 个可执行入口；外壳 4 个文件；前端 6 页面 + 9 组件 |
| 对外能力 | 56 个 Tauri 命令（前端实际调用 49 个）、15 个事件、20 个 CLI 子命令 |
| 数据存储 | `%APPDATA%\zcode-switch\` 下的原子 JSON 文件（不引入数据库） |
| 界面语言 | 中文 / English 全量双语（界面 + 托盘 + CLI `--lang`），中英各 404 个文案 key |
| 质量保障 | 200 个 Rust 单测、前端静态检查 21 文件对账、14 个变异自测、clippy `-D warnings` |
| 当前阶段 | 功能完整可日常使用；少数需要真实外部动作的功能仍待用户实机验收 |

一句话：**它把「ZCode 账号切换」从手工改文件的高风险操作，变成了有快照、有回滚、有额度、有网关联动的可视化桌面工具。**

---

## 1. 背景：为什么需要这个软件

### 1.1 手工换号的真实痛点

ZCode（智谱 Z.ai 的编码客户端）把登录态存在 `%APPDATA%\...\credentials.json` 里，值以 `enc:v1:` / `enc:v2:os:` 形式加密。想换一个账号，本质上要：

1. 找到并备份当前 `credentials.json`；
2. 准备另一份已登录的 `credentials.json` 覆盖它；
3. 杀掉所有 `ZCode.exe` 进程（包括正在跑 agent 的子进程）；
4. 重新启动客户端，等它重新读登录态；
5. 如果新登录态不被接受，客户端会**清空全部会话键**，等于把两个账号一起登出。

手工做这件事的问题：

- **不可逆**：覆盖前忘了备份就没了；
- **易失败**：密文格式差一个字段（例如漏了密钥指纹段），客户端直接判「OAuth 会话损坏」；
- **看不见额度**：哪个账号快用完了、还能撑几天，只能逐个登录去看；
- **与网关脱节**：本机 zcode2api 网关有自己的一套账号池，切换账号后网关并不知道。

### 1.2 这个软件做的事

把上面整条链路产品化：

- **快照**：把当前登录态存成一份带元数据的账号快照，可命名、可删除、可导出；
- **切换**：一键热切换（只杀 agent 子进程，尽量少中断）或完整切换（全部重启），失败自动回滚；
- **额度**：直连 billing 接口，实时看剩余额度、今日消耗、可撑天数；
- **网关**：发现/接管/启动本机 zcode2api，读账号池、密钥、用量，切换后自动把当前登录态同步进网关；
- **兜底**：备份导出、诊断导出、CLI 无界面操作。

---

## 2. 设计目标与边界

### 2.1 四条产品目标

1. **多账号快照管理 + 热切换**：继承 zcode-buddy v0.7.1 的核心能力，但适配 ZCode 4.1.2 的新格式。
2. **直连 billing 的实时额度看板**：每日聚合、可撑天数预测、低额度提醒。
3. **集成本机 zcode2api 网关**：状态、启停、账号同步、密钥、用量、IDE 接入配置。
4. **加密备份只导出** + buddy 旧数据一次性导入（按用户决定，2026-12-05 起不再提供导入入口）。

### 2.2 明确不做的

| 不做 | 原因 |
|---|---|
| 修改 ZCode 客户端本体 | 升级即失效，且违反使用条款风险 |
| 在应用内做 OAuth 登录表单 | 登录交给 ZCode 自己的 CLI/浏览器流程，复用官方链路 |
| 存储账号明文密码 | 只存客户端已经加密过的登录态 |
| 删除网关侧账号数据 | 网关 v1.6.6 没有删除账号 API；且属于删除外部服务数据，需用户明确授权 |
| 在 CI / agent 会话里自动切换 | 切换会杀掉自己所在的进程，必须有人为护栏 |

### 2.3 安全红线（写进代码与项目约定）

- `accounts/`、`*.zbak`、`credentials`、token、管理密码**永不进仓库**；
- 数据目录在 `%APPDATA%\zcode-switch\`，与仓库物理隔离；
- 解密验证只读内存，输出只给指纹，不打印明文；
- `ZCODE_SWITCH_DISABLE_SWITCH=1` 时切换/回滚必须直接报错（运行时护栏）；
- 测试不写真实凭据副本。

---

## 3. 技术选型与理由

| 选择 | 备选 | 为什么选它 |
|---|---|---|
| **Tauri 2** | Electron | 安装包小一个数量级；Rust 侧可直接调 Win32 API（凭据管理器、进程枚举、窗口控制），不需要 Node 原生模块 |
| **Rust 业务核心（zs-core）** | 逻辑写在前端 / 外壳 | 核心可被 CLI 复用，同一套逻辑有 GUI 和 headless 两个入口；强类型把「密文格式差一个字段」这类错误挡在编译期 |
| **zs-core 不依赖 tauri** | 单 crate | 强制分层：业务不知道 UI 存在，换外壳不影响业务；测试不需要起窗口 |
| **原子 JSON 文件** | SQLite | buddy 的快照/聚合格式可直接复用，省掉 schema 与迁移器；单用户 120 天数据 < 1MB，数据库收益为零 |
| **Vue 3 + Pinia** | React / 引入 UI 框架 | 单窗口 6 页，组件量小；不引 UI 框架是为了完全控制视觉（无边框标题栏、环形仪表、额度条） |
| **tokio** | async-std | Tauri 生态默认运行时，生态与超时原语齐全 |

**分层约束**（项目约定，CI 与 review 都按这个查）：

```
视图层（.vue）     只发意图，不碰文件 / 进程 / 网络
   ↓ store.run()
外壳层（src-tauri） commands / events / tray / scheduler，薄
   ↓ 纯函数调用
业务层（zs-core）   所有业务逻辑，纯库，可 CLI 复用
```

---

## 4. 整体架构

### 4.1 三层结构

```
┌──────────────────────────────────────────────────────────────┐
│  表现层  ui/  (Vue 3 + Vite + Pinia + vue-router)             │
│  6 个页面：Dashboard / Accounts / Gateway / Usage /           │
│            Settings / About                                   │
│  9 个组件：TitleBar / Sidebar / AccountCard / QuotaBar /      │
│            RingGauge / StatusPill / ConfirmDialog /           │
│            CaptchaModal / ToastStack                          │
│  i18n.js（中英 404 key）· api.js（IPC 封装）· store.js（状态）  │
└───────────────────────────┬──────────────────────────────────┘
                            │ Tauri IPC（invoke / event）
┌───────────────────────────▼──────────────────────────────────┐
│  外壳层  src-tauri/  (Rust，薄)                                │
│  main.rs       窗口 / 托盘 / 全局装配 / 日志 / 单实例           │
│  commands.rs   56 个命令：参数校验 → 调 zs-core → 序列化        │
│  state.rs      AppState：paths / store / switcher / settings  │
│  scheduler.rs  活动探测、自动领取、额度轮询等后台循环           │
└───────────────────────────┬──────────────────────────────────┘
                            │ 直接函数调用（同进程）
┌───────────────────────────▼──────────────────────────────────┐
│  业务层  crates/zs-core/  (Rust，纯库，不依赖 tauri)            │
│  账号域：store / switcher / session / crypto / fingerprint     │
│  额度域：quota / predict                                       │
│  网关域：gateway / gatewaydb / gatewayimport                   │
│  活动域：activity / claim / risk                               │
│  支撑域：paths / settings / backup / diag / autologin /        │
│          autostart / procutil / shellopen / trayicon           │
└───────────────────────────┬──────────────────────────────────┘
                            │ 文件 / 进程 / HTTP
┌───────────────────────────▼──────────────────────────────────┐
│  外部世界                                                      │
│  ZCode 客户端（credentials.json、ZCode.exe 进程）              │
│  zcode.z.ai billing API                                        │
│  本机 zcode2api 网关（web 6789 / v1 6780）                     │
│  Windows 凭据管理器（CredReadW）                               │
└──────────────────────────────────────────────────────────────┘
```

**为什么外壳这么薄**：`commands.rs` 里没有业务分支，只有「取参数 → 调一个 zs-core 函数 → 转 JSON」。这样同一段逻辑能被 GUI、CLI、单测三处复用，且行为一致。

### 4.2 运行时进程模型

```
zcode-switch.exe（本应用，GUI 子系统，无控制台窗口）
├─ 主线程：Tauri 事件循环 + 窗口
├─ tokio runtime
│   ├─ 额度轮询（默认 5 分钟，可配）
│   ├─ 活动探测循环（基础 20 min + 抖动）
│   ├─ 自动领取检查（60 s）
│   └─ 切换后网关同步（一次性后台任务）
└─ 子进程（按需）：
    ├─ ZCode.exe（枚举 / 结束 / 拉起）
    └─ zcode2api.exe（发现已有实例或自行 spawn）
```

启动时：单实例检查 → 载入设置 → 建 `AppState` → 建托盘 → 按设置决定是否自动拉起网关 → 按设置决定是否自动采纳当前登录态 → 注册事件与后台任务。

关闭时：默认「关闭到托盘」；真正退出才释放。

### 4.3 关键数据流

**切换账号**

```
用户点「切换」
  → commands::account_switch(id, mode)
  → switcher::switch_to()
      1. 读目标快照，校验完整性
      2. 备份当前登录态到 .last/
      3. 按 mode 结束进程（hot：只杀 agent 子进程；full：全部 ZCode.exe）
      4. 原子写目标 credentials.json（tmp + rename）
      5. 等客户端重新读起（轮询 ≤ 8s）
      6. 失败 → 自动回滚 .last/
  → emit account:switched
  → spawn_gateway_sync（后台 import-local）
  → emit gateway:synced / gateway:sync-failed
```

**刷新额度**

```
quota_refresh
  → 逐账号（并发 2，间隔 800ms）
      → 解密 token → 复刻身份头 → GET billing/current + balance
      → 归一化 → 写回快照 + 更新 daily.json
      → emit quota:updated{accountId, quota}
      → 失败 emit quota:error
  → 前端 Pinia 增量合并，不整页重取
```

**网关同步**

```
account_switch 成功
  → spawn 后台任务
      → 网关在运行？
         否 → 静默跳过（不强行拉起）
         是 → POST /api/accounts/import-local
              → 成功 emit gateway:synced + gateway:accounts-changed
              → 失败 emit gateway:sync-failed{message}
```

### 4.4 数据模型与存储

全部落在 `%APPDATA%\zcode-switch\`（可用设置改），与仓库隔离。

| 路径 | 内容 | 说明 |
|---|---|---|
| `accounts\<shortId>.json` | 账号快照 | 字段与 buddy 完全一致，便于互相导入导出 |
| `daily.json` | 120 天每日聚合 | `{version, days:{date:{accounts:{id:{total,models}}, total}}}`，与 buddy 同构 |
| `settings.json` | 设置 | 版本化 + 原子写 + 深合并补丁 |
| `.last\credentials.json` | 切换前备份 | 回滚用，与 buddy 同款 |
| `logs\app.log` | 运行日志 | 1 MB 轮转，GUI 无控制台 |
| `version-cache.json` | 版本检查缓存 | 成功缓存 6 h，失败 1 h 后重试 |

**账号快照字段**（对外 camelCase，与 buddy 快照 / 控制台 API 兼容）：

```jsonc
{
  "id": "40f5****-****-****-****-************",  // 完整 user_id
  "shortId": "40f5****",                          // 文件名与展示用
  "name": "L***",                                 // 用户可改名
  "email": "l***@gmail.com",
  "userId": "40f5****-...",
  "provider": "zai",
  "plan": "…",
  "credentials": { /* 加密后的登录态原文 */ },
  "quota": { /* 最近一次刷新的额度快照 */ },
  "createdAt": 1700000000000,
  "updatedAt": 1700000000000,
  "source": "capture" | "gateway" | "buddy"
}
```

**为什么用 shortId 做文件名**：完整 UUID 做文件名在 Windows 上没问题但难读；短 id 前 8 位在同一用户下足够区分，且与 buddy 的命名习惯一致。

---

## 5. 核心机制（重点）

这一章讲「为什么这么设计」和「具体怎么实现」，是理解整个项目的关键。

### 5.1 凭据加密体系

ZCode 4.1.2 的密文格式：

```
enc:v2:<source>:<keyFingerprint>:<nonce_b64url>.<tag_b64url>.<cipher_b64url>
```

- `source` ∈ `os` | `env`
- `keyFingerprint` = `sha256(key)` 的 hex **前 24 位小写**
- 算法 AES-256-GCM，nonce 12 B，tag 16 B

三种解密路径：

| 前缀 | 密钥来源 | 实现 |
|---|---|---|
| `enc:v1:` | `sha256("zcode-credential-fallback:<platform>:<homedir>:<username>")`，或 `ZCODE_CREDENTIAL_SECRET` | Rust 复刻，逐候选密钥试解 |
| `enc:v2:os:` | Windows 凭据管理器 | `CredReadW`（CRED_TYPE_GENERIC），TargetName = `<sha256hex(credentials.json 绝对反斜杠路径)>.ZCode Credential Encryption` |
| `enc:v2:env:` | `ZCODE_CREDENTIAL_SECRET` 环境变量，或同目录 `credential-secret` 文件 | 读文件/环境变量取 32 字节密钥 |

三个容易踩死的细节：

1. **`credential-source` 文件内容必须恰为 `os` + 换行**（3 字节 `6f 73 0a`）。ZCode 精确比较、不 trim；不符就抛 `CREDENTIAL_SECURE_STORAGE_UNAVAILABLE`。
2. **TargetName 用的是 `credentials.json` 绝对路径的 sha256**，路径必须反斜杠、区分大小写。用错路径就取不到钥匙。
3. **写密文时必须带 keyFingerprint 段**。早期实现写成 `enc:v2:os:<n>.<t>.<c>`（少一段），ZCode 解析时按 `:` 拆成恰好 3 段，指纹段不匹配就判 `ZCODE_CREDENTIAL_DECRYPT_FAILED`，host 收到该错会**清空全部会话键**——表现就是「切换完被登出，两个账号一起没了」。这个坑是项目里最贵的一个，现在切换前会自动修复缺失的指纹段。

### 5.2 快照与「ZCode 会不会接受」的预判

切换 = 把快照写进 `credentials.json` 再让 ZCode 读。所以写入前必须按它的验收逻辑逐条过一遍，`session::check_session` 就是这套规则的复刻：

1. **会话键全部可解密**：`oauth:active_provider`、`oauth:session_revision`、`zcodejwttoken`、`oauth:linked_bigmodel`、`oauth:<p>:access_token` / `:refresh_token` / `:user_info`——任一解不开，ZCode 清空整个会话；
2. `oauth:active_provider` 必须是已启用 adapter 的 provider（实证 `zai`、`bigmodel`，常量另见 `zai_cn`）；
3. `oauth:<p>:user_info` 必须能解析出资料：`id` / `username` / `displayName` 三者都是字符串；zai 系另接受上游原始资料 `{user_id, name, email, avatar}`；
4. zai 系必须有 `zcodejwttoken`；带 `exp` 的 JWT 若 `now + 30s >= exp` 判过期并清会话（没有 `exp` 视为未知，不拦）；
5. `oauth:session_revision` 应是新生成的随机 uuid，只用于并发变更检测，不要多账号共用。

这套预判让「导入网关账号」能在入库前就告诉用户「这份登录态 ZCode 不会接受」，而不是等切换后才发现被登出。

### 5.3 切换安全模型

**两种模式**：

- **热切换（hot）**：枚举命令行含 `.cjs app-server` 的 ZCode 子进程 → `taskkill /F /T` → 等 700 ms → 写登录态 → 轮询 respawn（≤ 8 s）。主窗口不动，中断最小。
- **完整切换（full）**：结束全部 `ZCode.exe` → 写登录态 → 重新拉起。适合热切换枚举失败或没有 agent 子进程时。

**五道保险**：

1. **完整性校验**：`credentials.json` 必需；`config.json` 在 4.1.2 已不存在，写 null 并跳过；
2. **原子写**：`tmp + rename`（Windows `fs::rename` 带 `MOVEFILE_REPLACE_EXISTING`，可覆盖目标）；
3. **切换前备份**：整个目录复制到 `.last/`；
4. **失败自动回滚**：写失败或 respawn 超时，用 `.last/` 还原；
5. **人为护栏**：`ZCODE_SWITCH_DISABLE_SWITCH=1` 时所有切换/回滚命令直接报错。

**为什么必须有护栏**：开发这个软件时，我自己就跑在 ZCode 的 agent 会话进程里。真跑一次切换，会把自己所在的进程杀掉。所以全程用可注入的 `ProcessBackend` 抽象 + `FakeBackend` 做单测，真实环境交给用户点。

**中继密钥保活**：切换时把当前登录态里的 `web-remote-control:external-relay:pass_hash` 写进目标快照，避免换号后远程控制连接断掉。

### 5.4 额度：直连 billing

```
GET https://zcode.z.ai/api/v1/zcode-plan/billing/current?app_version=<ver>
GET https://zcode.z.ai/api/v1/zcode-plan/billing/balance?app_version=<ver>
Authorization: Bearer <token>
```

- **token 候选顺序**：`zcodejwttoken` → `oauth:<active>:access_token`；
- **身份头必须复刻**：`http-referer`、`user-agent: ZCode/<ver>`、`x-zcode-app-version`、`x-title`、`x-platform`、`x-client-language`、`x-client-timezone`、`x-os-category`、`x-os-version`、`x-request-id`(uuid)、`x-device-mid`（来自 `telemetry-state.json`）。**缺 `x-device-mid` 时 balance 直接 400**——这是从 buddy 的实现里挖出来的。
- **响应归一化**：`balances[]{entitlement_id, show_name, total_units, used_units, remaining_units, available_units, period_start, period_end, expires_at}`、`plans[]{user_plan_id, plan_id, name, status, starts_at, ends_at, entitlements[]}`。
- **日志兜底**：接口失败时，从 `~/.zcode/v2/logs/YYYY-MM-DD.log` 里找 `billing/balance 请求完成 {` 标记，按括号配对取出 JSON（buddy 同款算法）。这样断网时也能显示上次的额度。

**模型名不写死**：实测是 `GLM-5.4`（buddy 文档写的是 5.3），所以模型卡按 `show_name` 动态渲染。

**刷新调度**：一次刷新全部账号，并发 2、账号间 800 ms 间隔，避免触发风控。逐账号 `emit quota:updated`，前端增量合并。

**落盘失败不发成功事件**：如果写快照失败，就不发 `quota:updated`——否则前端会按磁盘旧数据重取，等于骗用户「刷新成功」。

### 5.5 可撑天数预测

口径（2026-12-05 更正过一次）：

```
可撑天数 = 该账号剩余额度 ÷ 该账号最近 7 个「有消耗的完整天」的日均消耗
```

- 分子分母必须是**同一个账号**（此前分母误用全部账号合计，预测偏乐观）；
- 当天还没过完，用量只是零头，**不计入**；
- 一个完整天都没有 → 不给结果，界面提示「攒满一个完整天的用量后显示」。

### 5.6 网关集成（zcode2api v1.6.6）

**实证事实**：网关是 `7sen1ot/zcode2api v1.6.6`，Apache-2.0，不是原计划的 Educational Use License。端口 web 6789 / v1 6780，记录在 `data/ports.json`。本机是「每天 19:05 启动、19:15 停止」的短时模式（计划任务），不是常驻服务。

**集成面**：

| 用途 | 调用 |
|---|---|
| 状态/版本 | `GET /healthz`（免登录，两个端口都试）+ `data/ports.json` |
| 控制台会话 | `POST /api/auth/login {password}` → `{token}`，后续 `Authorization: Bearer` |
| 账号池 | `GET /api/accounts` |
| 推送当前登录 | `POST /api/accounts/import-local {}`（空 body，网关自己读本机凭据） |
| 用量 | `GET /api/usage/stats?hours=N`、`GET /api/dashboard?hours=N` |
| 密钥 | `GET /api/keys` / `POST /api/keys` / `DELETE /api/keys/{id}` |
| IDE 接入 | OpenAI: `http://127.0.0.1:<gw>/v1`；Anthropic: `http://127.0.0.1:<gw>`；Key = 控制台创建的网关密钥 |

**接管逻辑**：读 `ports.json` → 进程是否存活（pid 反查 exe 路径，防止杀错进程）→ `/healthz` 通过即「已接管」；否则按设置里的 sidecar 路径 spawn `zcode2api.exe --root <dir>`，轮询 `ports.json` + `/healthz` 就绪（≤ 15 s）。崩溃自动重启，指数退避，最多 5 次。

**两类 401 必须分开**（这是一个真实 bug 的产物）：

- `/api/*` 管理 API 的 401 = 控制台会话过期 → `GatewayUnauthorized`，命令层重新登录并重试一次；
- `/v1/*` Bearer 的 401/403 = **网关密钥无效** → `GatewayKeyInvalid(String)`，透出网关真实消息（实证 `{"error":{"code":"invalid_api_key","message":"无效密钥"}}`）。

旧代码把两者混为一谈，密钥无效时误报「网关会话过期，请重新登录」，把用户引向错误方向。

**两把钥匙别搞混**（界面上最容易踩的坑）：

| 名称 | 来源 | 用途 |
|---|---|---|
| 控制台管理密码 | `data/admin-password.txt` | 登录 `http://127.0.0.1:6789` 控制台、让应用读账号池/建密钥 |
| `/v1` 网关密钥 | 控制台「密钥」页创建，**明文只显示一次** | 给 IDE 和「查询可用模型」用 |

### 5.7 网关账号导入：全量 vs 差异

网关库 `zcode2api.db` 里存的是加密 token，没有完整用户资料。导入时：

- **取名顺序**：JWT 里的 `username` → label 去掉 `OAuth-` 前缀 → `user_id` 前几位；
- **email 为 None**、**quota 为 None**（额度要等它成为当前账号并刷新过才有）；
- 入库前用 `session::check_session` 预判 ZCode 会不会接受，不接受就跳过并带回原因。

**两种导入范围**：

| 入口 | 范围 | 为什么 |
|---|---|---|
| 显式「从网关导入账号」/ `zs-cli gateway-adopt` | 全量 | 用户明确要「把网关里的都搬过来」 |
| 浏览器登录（`gateway_oauth_login`） | **只导入本次新增/令牌变化的账号** | 避免本地删掉的账号被网关里残留的记录同步回来 |

差异导入的实现：授权前记录 `label -> enc_tokens` 指纹（`gateway_token_snapshot`），授权后算差异（`changed_labels`），只导入差异账号（`import_changed_since`）。授权前后读快照失败时退回全量，避免登录完一个账号都没有。

### 5.8 活动探测与自动领取

三个开关，默认全关：`activityProbe`（后台探测）、`autoClaim`（发现已开始未领取就领）、`claimAtEffective`（只在权益生效时间到后领；两个都开时 `autoClaim` 优先）。

**节奏常量**（`activity.rs` 顶部，改这里就够）：

- 基础间隔 20 min + 抖动 5 min；
- 低活跃窗口每小时一轮；
- 同账号最小间隔 60 min；低额度账号 3 h；
- 每账号每天最多 20 次；每轮最多 2 个账号；
- 调度器另要求请求间隔 20~90 s 随机，启动后先等 30 s。

**自动领取**：每 60 s 检查一次，与手动领取共用 `begin_claim`；开始领取时把主窗口拉到前台，需要验证码就走原有浮层（`CaptchaModal`）。

**失败后的暂停策略**：

| 情况 | 处理 |
|---|---|
| 成功 / 终态失败 | 移出看板 |
| 错误码 1005 | 等到 `nextAt`；没有就 60 min |
| 验证码风控 / 3007 | 暂停 1 h |
| 暂时性失败 | 10 min |
| 手动取消 | 1 h |

**托盘提示**：有未领活动时菜单顶部多一项「【新活动】{摘要}」，图标每 600 ms 闪红点；点击清提示、打开主窗口并发 `activity:open`。通知去重是**会话级**的——下次启动会再提醒一次，宁可多提醒。

### 5.9 备份与诊断

**备份**：`.zbak` **只导出、不导入**（用户决定）。导出走系统「另存为」，默认名 `zcode-switch-backup.zbak`，过滤器 `*.zbak`；可选 `ids` 按单个账号导出。`crypto::zbak_import` 降为 `pub(crate)`，只留测试调用来保证导出的文件 buddy 仍认。

**诊断**：

- 版本检查抓 `https://zcode.z.ai/cn/changelog` 解析最新版本号，缓存 6 h（失败 1 h 后重试）；
- 导出走原生另存为 → JSON，**脱敏**：JWT、≥32 位连续串、邮箱打码；账号只留 id 前 4 位、凭据种类、可用 token 数量；附日志末 200 行。

### 5.10 前端的两条硬契约

**契约一：命令成功/失败必须可区分。**

后端返回 `()` 的命令（删除账号、删除网关密钥、停网关…）经 Tauri IPC 变成 `null`。前端原本用 `if (r !== null)` 判断成功——成功时 `r` 恰好是 `null`，于是「成功」被当成「失败」：文件已删，但界面不刷新也不提示，要重开页面才看到账号消失。

现在 `store.run()` 统一契约：

```
成功 → 返回非 null（unit 归一成 true）
失败 / 防重入 → 返回 null
```

一处修复覆盖全部 unit 命令。

**契约二：后端发出的事件，前端必须监听。**

`ui/scripts/check.mjs` 扫描 `src-tauri/src/*.rs` 里所有 `emit("…")`，与前端 `store.js` 的 `on('…')` 对账；少一个就报错并带文件名和行号。

---

## 6. 命令、事件与 CLI 契约

### 6.1 Tauri 命令（56 个，前端调用 49 个）

按领域分组：

| 领域 | 命令 |
|---|---|
| 账号 | `accounts_list` `account_capture` `account_rename` `account_remove` `account_adopt_current` `login_state_fingerprint` `login_browser_add` |
| 切换 | `account_switch` `account_rollback` |
| 额度 | `quota_refresh` `quota_overview` `usage_daily` |
| 网关 | `gateway_status` `gateway_start` `gateway_stop` `gateway_restart` `gateway_login` `gateway_accounts` `gateway_import_local` `gateway_import_accounts` `gateway_keys` `gateway_key_create` `gateway_key_delete` `gateway_usage` `gateway_log_tail` `gateway_db_snapshot` `gateway_models` `gateway_oauth_login` |
| 活动 | `activity_list` `activity_tip_clear` `claim_preview` `claim_start` `claim_cancel` `claim_refresh` `claim_current` `claim_captcha_config` `claim_captcha_submit` |
| 设置 | `settings_get` `settings_update` `autostart_status` `autostart_set` `zcode_pick_path` `zcode_set_path` `launch_zcode` |
| 备份/诊断 | `backup_pick_path` `backup_export` `buddy_import` `diag_version_check` `diag_export` |
| 窗口/系统 | `window_minimize` `window_toggle_maximize` `window_close` `tray_refresh_language` `app_info` `open_data_dir` `open_external` |

> 前端只调用其中 49 个；窗口按钮等由 `api.js` 直接封装，不计入业务命令。

### 6.2 事件（15 个）

| 事件 | 载荷 | 触发 |
|---|---|---|
| `account:switched` | `{id,name}` / `{rolledBack:true}` | 切换或回滚成功 |
| `quota:updated` | `{accountId,quota,auto}` | 单账号额度刷新成功 |
| `quota:error` | `{accountId,message}` | 单账号额度刷新失败 |
| `gateway:status` | `{running,version,ports}` | 网关状态变化 |
| `gateway:accounts-changed` | `{}` | 网关账号池变化 |
| `gateway:synced` | `{accountId,imported}` | 切换后 / 手动导入成功 |
| `gateway:sync-failed` | `{message}` | 切换后同步失败 |
| `activity:new` | `{tip,count}` | 发现新活动 |
| `activity:open` | `{}` | 托盘入口点击 |
| `claim:auto` | `{account,plan,planId,accountId}` | 自动领取已发起 |
| `claim://result` | `{ok,message,...}` | 单次领取结果（成功/失败/取消） |
| `login:progress` | `{phase,...}` | 浏览器登录进度 |
| `app:error` | `{message}` | 未捕获错误 |
| `tray:capture` | `{}` | 托盘「保存当前账号」 |
| `tray:refresh` | `{}` | 托盘触发刷新 |

### 6.3 CLI（20 个子命令）

```
zs-cli status / list / capture / use / quota / claim-preview / rename / delete
        rollback / kill / launch / behavior / setpath / diagnose
        backup-export / buddy-import
        gateway-status / gateway-accounts / gateway-import-local / gateway-adopt
```

- 全局 `--lang zh|en`（默认 zh，可用 `ZS_CLI_LANG`），只翻 CLI 自己的标签、表头、帮助；`zs-core` 库返回的错误信息仍是中文；
- `--json`：成功 `{ok:true,…}`、失败 `{ok:false,error}` 且退出码 1；
- `use --full` 在 ZCode 运行中需要 `--force`；
- 文案机制：`zs-cli.rs` 里不许直接 `println!`，一律走 `say!` / `prompt!` / `msg!`；每个中文字面量（含 `///` 帮助文本）必须登记在 `text.rs` 的 `EN` 表（139 条，按 UTF-8 字节序排序、二分查找），10 个单测扫描强制执行。

---

## 7. 功能地图

### 7.1 页面：仪表盘 Dashboard

日常打开先看的一页，回答「现在什么状态、有没有钱、要不要动手领」。

- **四个统计卡**：全部账号剩余总量、今日已用、快照数量、低额度账号数；
- **当前账号额度卡**：环形仪表（`RingGauge`）+ 分模型额度条（`QuotaBar`）+ 有效至时间；
- **活动领取看板**：
  - 待领取（含生效时间、到点倒计时）；
  - 生效中 / 冷却中（带原因）；
  - 历史记录；
  - 「其它账号上探测到的活动」——探测循环在非当前账号上发现的活动也会列出来，避免为了看一眼而切号；
- **账号额度列表**：按剩余额度排序，低额度高亮，附可撑天数；
- **网关状态条**：运行中/已停止、版本、端口；未运行给「去启动」入口。

设计取舍：仪表盘只读 + 轻动作（刷新、领取），重操作（切换、删除）都放在账号页，避免误触。

### 7.2 页面：账号 Accounts

核心页。

- **顶部操作条**：搜索框、保存当前账号（capture）、浏览器登录添加、回滚、导出全部备份；
- **自动采纳条**：检测到本机已有登录态但本地没有对应快照时，提示「发现未保存的登录态」→ 一键采纳（`account_adopt_current`）；首次启动时账号页不会是空的；
- **账号卡**（`AccountCard.vue`）：
  - 名称（可重命名）、邮箱或 userId、provider 徽章、来源徽章（capture / gateway / buddy）；
  - 额度条 + 剩余 + 有效至；
  - 当前账号标记；
  - **网关同步状态**：「网关已同步 时间」/「网关未同步（切换到该账号后自动导入）」——只在当前账号上显示；
  - 操作：切换（hot/full）、重命名、导出单个、删除。
- **危险操作确认**：删除走 `ConfirmDialog`，明确写「只删本地快照，不影响 ZCode 登录态，也不删网关账号」。

### 7.3 页面：网关 Gateway

信息密度最高的一页，分五个区块：

1. **状态区**：运行中/已停止、版本、web 端口 / v1 端口、「已接管外部实例」标记；启动 / 停止 / 重启；打开控制台。
2. **网关池账号**：表格（名称 / 状态 / 剩余 / 最后使用 / JWT 有无）；「导入本机登录态」按钮；查询失败时**显示错误原因**，不再伪装成「暂无账号」。
3. **网关密钥**：密钥列表（名称 / 创建时间 / 最后使用）、创建、删除；**空列表显示「暂无密钥」**，不显示伪造的圆点。
4. **IDE 接入**：
   - OpenAI 兼容：Base URL `http://127.0.0.1:<gw>/v1`、API Key（掩码/明文切换，空值显示「未配置」且禁用查看）、Model；
   - Anthropic 兼容：Base URL `http://127.0.0.1:<gw>`；
   - 一键复制配置；「查询可用模型」在密钥为空时直接引导去设置页，不发注定失败的请求。
5. **网关库（只读）**：直读 `zcode2api.db` 的账号元数据（`gateway_db_snapshot`），说明「这是网关自己的账号池，删本地账号不影响这里」；「导入为可切换账号」把选中的账号转成 ZCode 格式快照。

### 7.4 页面：用量 Usage

- 今日 / 昨日 / 本周切换；
- 按账号汇总表：今日消耗、剩余、占比；
- 柱状图（纯 CSS/SVG，不引图表库）；
- 空态提示「还没有用量数据」。

数据来自 `daily.json` 的 120 天聚合，与 buddy 同构，所以 buddy 的历史数据导入后能直接接上。

### 7.5 页面：设置 Settings

分五组：

| 组 | 项 |
|---|---|
| 账号与切换 | ZCode 安装路径（浏览/设置/启动）、自动采纳当前登录态、自动切换、轮询间隔、低额度阈值与冷却 |
| 行为 | 开机自启、关闭到托盘、界面语言（立即生效，托盘同步重建） |
| 活动与领取 | `activityProbe` / `autoClaim` / `claimAtEffective` 三个开关 + 说明 |
| API 网关 | sidecar 根目录、控制台管理密码、`/v1` 网关密钥（明确写「不是管理密码」）、网关自启、**切换后同步网关**（默认开） |
| 数据 | 数据目录（打开）、导出备份、buddy 旧数据导入 |

每个开关下面都有一行小字解释「开了会发生什么、默认值、有什么副作用」，不用去翻文档。

### 7.6 页面：关于 About

版本号、许可证、免责声明、数据目录、检查更新（`diag_version_check`）、导出诊断日志（`diag_export`，脱敏 JSON）。

### 7.7 系统托盘

- 显示/隐藏主窗口；
- 保存当前账号；
- 启动 ZCode；
- **【新活动】{摘要}**（仅有未领活动时出现，点击清提示并打开主窗口）；
- 切换账号子菜单（快捷切换最近账号）；
- 退出。

托盘图标在有新活动时每 600 ms 闪红点。托盘是原生菜单，**拿不到前端的响应式语言**，所以改语言后必须调 `tray_refresh_language` 重建菜单——这条写进了项目约定，因为漏掉就会出现「界面英文、托盘中文」。

### 7.8 无边框窗口

- 自绘标题栏（`TitleBar.vue`）：拖拽区、最小化/最大化/关闭；
- 关闭默认到托盘（可关）；
- 窗口尺寸 1120×720，`windows_subsystem = "windows"`，启动**不弹任何控制台窗口**（PE 头 Subsystem = 2，进程下无 `conhost.exe`，实机验证过）。

---

## 8. 质量保障体系

这个项目的验证不是「跑一下能开就行」，而是四层：

### 8.1 第一层：Rust 单测（200 个）

- `zs-core`：**190 passed / 5 ignored**；
- `zs-cli`：**10 passed**（主要验证文案表完整性与双语同步）。

几个有代表性的测试思路：

| 测试对象 | 怎么测 |
|---|---|
| 凭据解密 | 构造 enc:v1 / enc:v2:os / enc:v2:env 三种密文，断言解密结果与指纹；错误指纹断言报 `DECRYPT_FAILED` |
| 切换 | 注入 `FakeBackend` 记录「杀了哪些进程、写了什么文件、回滚了几次」，不碰真实进程 |
| 网关客户端 | 起一个最小 HTTP mock server（`testutil.rs`），断言请求头、路径、401 语义映射 |
| 网关导入 | 造一个临时 `zcode2api.db` + 密钥，断言导入数量、跳过原因、差异导入不复活已删账号 |
| 额度 | mock billing 响应，断言归一化字段、token 候选顺序、日志兜底解析 |
| 活动策略 | 纯函数：给定时间、状态、历史，断言「下一轮该不该探测 / 该不该领 / 暂停多久」 |
| 设置 | 断言深合并补丁不丢未提及字段、默认值正确 |
| CLI 文案 | 扫描 `zs-cli.rs` 所有中文字面量，断言都在 `text.rs` 的 `EN` 表里且表按字节序排序 |

`5 ignored` 是需要真实网络、真实凭据或耗时较长的用例，默认不跑。

### 8.2 第二层：前端静态检查（`npm run typecheck`）

不是 TypeScript 类型检查，而是这个项目自己写的**契约检查**（`ui/scripts/check.mjs`，纯 Node，无依赖）。它扫描：

1. **命令对账**：前端 `call('xxx')` 的每个命令名，必须在 `commands.rs` 里存在——拼错命令名在运行时才报错，这里编译期就抓住；
2. **参数对账**：调用传的参数名与 Rust 命令签名对得上；
3. **事件对账**：后端 `emit("…")` 的每个事件，前端 `on('…')` 必须监听（扫全部 `src-tauri/src/*.rs`，报错带文件名行号）；
4. **i18n 对齐**：中英两张表 key 必须完全一致（各 404 个）；`.vue` / `store.js` 里不许出现写死的中文字面量；模板里引用的 `t('key')` 必须存在；
5. **模板变量**：模板里用到的变量必须在 `setup()` 里定义；
6. **`store.run()` 契约**：锁住「成功返回非 null」这条规则，防止 unit 命令的成功又被判成失败。

当前结果：**21 个文件、49 个命令、15 个事件，zh / en 各 404 个 key**。

### 8.3 第三层：检查脚本自测（`npm run typecheck:selftest`）

光有检查不够——检查脚本自己写错了，会把好代码判成坏，或者漏掉坏代码。所以有一个变异测试：**故意注入 14 种错误**，断言检查脚本每一种都能抓到。

14 个变异覆盖：命令名拼错、参数名不匹配、事件未监听、i18n 缺 key、i18n 多 key、写死中文、模板未定义变量、`run()` 契约被破坏、脚本语法错误等。

当前：**14 个变异全部被抓到**。

### 8.4 第四层：编译与端到端

- `cargo clippy --workspace --all-targets -- -D warnings`：零警告；
- `cargo build --workspace` + `npm run build`；
- 端到端只读验证：`zs-cli --lang en status / list / quota`（quota 会真实请求 billing，一次即可）。

### 8.5 验证基线（每次改动都跑）

| 命令 | 期望 |
|---|---|
| `cargo test --workspace` | zs-core 190 passed / 0 failed / 5 ignored；zs-cli 10 passed |
| `cargo clippy --workspace --all-targets -- -D warnings` | 无警告 |
| `cd ui && npm run typecheck` | 21 文件 / 49 命令 / 15 事件 / 中英各 404 key |
| `cd ui && npm run typecheck:selftest` | 14 个变异全抓到 |
| `npm run build`、`cargo build --workspace` | 通过 |

> 注意：`ZCODE_SWITCH_DISABLE_SWITCH=1` 会让切换器单测集体失败（它们要调 `apply_state`），这个变量是**运行时护栏**，基线不带它。
> 本机还有个噪音：应用运行时 `tauri-codegen` 写 asset 会报 `os error 5`，跑 clippy/build 前先结束 `zcode-switch.exe`。

---

## 9. 本次工作记录

时间跨度 2026-12-04 → 2026-12-06。按「从零到可用」再「按用户反馈修 bug」两条线记录。

### 9.1 阶段一：侦察与推翻假设（12-04）

原计划基于三份旧文档（`zcode-merge-plan.md` / `zcode-tauri-plan.md` / `zcode-ui-design.md`），与实际环境有 **5 处重大偏差**，全部实证修正：

| # | 原假设 | 实测 | 影响 |
|---|---|---|---|
| 1 | 网关是 D3-vin v1.1.2，Educational Use License | `7sen1ot/zcode2api v1.6.6`，Apache-2.0 | 许可证隔离风险消失，可合法随附分发 |
| 2 | 网关端口 3101，`.env` 双 key | web 6789 / gateway 6780，`data/ports.json` 动态记录 | 集成层改成读 ports.json，不写死 |
| 3 | 账号入库 `POST /api/accounts/add` 推 JWT | `POST /api/accounts/import-local`（空 body，网关自读本机凭据） | 逐账号推送 v1.6.6 已移除，改为调 import-local |
| 4 | 凭据是 enc:v1（字符串 fallback 密钥） | 8/8 个值已是 `enc:v2:os:`（Windows 凭据管理器） | buddy 的 v1 解密器完全失效，必须用 `CredReadW` |
| 5 | 登录态 = credentials.json + config.json | 4.1.2 已无 config.json，provider 配置进了 provider_config.json | 快照变单文件；buddy 的「快照不完整」判断会直接抛错 |

顺带确认：buddy v0.7.1 在当前客户端上已部分失效（要求双文件、版本号写死 3.14.4、v1 解密器读不了 v2）。**这解释了为什么必须重写而不是移植。**

另外两条环境事实决定了架构：

- 本机网关是「每天 19:05 启、19:15 停」的短时模式 → 必须支持「接管已运行实例」+「spawn 自有实例」双形态；
- 开发时我自己跑在 ZCode 的 agent 会话里，而热切换本质是杀这些进程 → 全程不实跑切换，用 `ProcessBackend` 抽象 + `FakeBackend` 单测 + 环境变量护栏。

### 9.2 阶段二：从零搭出可用应用（12-04 → 12-05）

按里程碑推进：

| 里程碑 | 内容 |
|---|---|
| M0 | workspace + zs-core 全模块 + 测试骨架 |
| M1 | 垂直切片：CLI 读真实登录态 → 解密 → 指纹 → billing 查询 |
| M2 | Tauri 外壳（commands/events/tray）+ Vue 六页 UI |
| M3（部分） | 托盘、开机自启、关闭到托盘、中英双语 |
| M4（部分） | 网关集成：状态/启停/账号池/密钥/用量/日志/库只读 |

期间的关键突破：**找到「切换后被登出」的真正原因**——我们写出的密文缺了 `keyFingerprint` 段，ZCode 判定会话损坏并清空全部键。修复后切换链路才真正可用。

### 9.3 阶段三：按用户反馈修 bug（12-05 → 12-06）

这一段是最近几轮的主要工作，六个问题都不是「功能没写」，而是**设计与契约的缺陷**，值得逐个记录。

#### 问题 1：删掉的账号，浏览器登录后又回来了

**现象**：用户删掉 3 个账号，用浏览器登录 1 个新账号，结果 4 个账号又都出现了。

**根因**：两处范围不一致。

- 应用里「删除」只删本地快照文件（`Store::delete_account` → `remove_file`），**没有动网关账号池**；
- 「浏览器登录添加」授权成功后调 `import_from_gateway`，**全量同步网关账号池**。

于是本地删掉的账号因为网关里还留着，被重新导回来了。不是显示问题，是导入范围的设计问题。

**修法**（用户选的「只导入本次账号」）：

- 授权前记录网关账号池的 `label -> enc_tokens` 指纹（`gateway_token_snapshot`）；
- 授权后算差异（`changed_labels`），只导入新增 / 令牌变化的账号（`import_changed_since`）；
- 授权前后读快照失败时退回全量导入，避免登录完一个账号都没有；
- 显式「从网关导入账号」入口仍保持全量——用户明确要求搬全部时才搬全部。

**验证**：新增 3 个单测（差异识别、刷新已存在账号、过滤导入不复活已删账号）。

#### 问题 2：点删除后界面不实时刷新

**现象**：点删除，卡片不消失，也不弹提示；重开页面才发现账号没了。

**根因**：`store.run()` 无法区分「成功但返回 null」和「失败返回 null」。

- `account_remove` 返回 `Ok(())`，经 Tauri IPC 序列化成 `null`；
- 前端 `AccountCard.vue` 用 `if (r !== null)` 判断成功；
- 成功时 `r` 就是 `null` → 被判成失败 → 不刷新、不提示。

同类问题还影响「删除网关密钥」（`gateway_key_delete`）、「停止网关」（`gateway_stop`）。

**修法**：在 `store.run()` 层统一契约——成功把 `null`/`undefined` 归一成 `true`，失败与防重入返回 `null`。一处修覆盖所有 unit 命令。

**防回归**：在 `check.mjs` 加一条静态检查锁住这个契约，并在 `check.selftest.mjs` 加对应变异（自测从 13 变 14 个）。

#### 问题 3：网关密钥明明「配好了」，却报「未配置」

**现象**：网关页 API Key 一行显示一串圆点，点「查询可用模型」却报「网关密钥未配置」。

**根因**：伪造的掩码。

```js
// 旧代码
'•'.repeat(Math.min(12, apiKey.value.length || 8))
```

密钥为空时 `length` 是 `0`，`0 || 8` 兜底成 `8`，于是显示 **8 个圆点**——看起来像已配置。数了截图正好 8 个点，和这个 bug 完全吻合。真实情况是 `settings.gateway.gatewayKey` 为空。

**修法**：

- 空值显示明确的「未配置」（`gw.keyNotSet`），不画圆点；
- 查看/复制按钮在空值时禁用；
- 「查询可用模型」在空值时前端直接引导去设置页，不再发注定失败的请求。

#### 问题 4：密钥配好了，却报「网关会话过期，请重新登录」

**现象**：API Key 已是真实掩码（密钥确实填了），查询模型报会话过期。

**根因**：两类 401 混为一谈。

用无效密钥实测网关 `/v1/models`：

```
HTTP 401 {"error":{"code":"invalid_api_key","message":"无效密钥"}}
```

这是**网关密钥无效**（网关密钥表里是空的），但代码把 `/v1` 的 401 一律映射成 `GatewayUnauthorized`，文案是「网关会话过期，请重新登录」——那是**管理控制台会话**的语义。用户被引向「重新登录控制台」，而真正该做的是去控制台「密钥」页创建密钥。

**修法**：

- 新增 `ZsError::GatewayKeyInvalid(String)`，与 `GatewayUnauthorized` 分离；
- `models()` 在 401/403 时解析网关返回的 `error.message`，透出真实原因，文案引导到「控制台「密钥」页 + 设置页」；
- 管理 API 的 401 仍走原来的重登录重试。

**验证**：新增单测锁定 `/v1/models` 401 的映射语义。

#### 问题 5：账号池只有 1 个，网关里却有 4 个

**现象**：用户以为「删了没生效」。

**结论**：不是 bug，是两套独立存储。

| 显示位置 | 数据来源 | 含义 |
|---|---|---|
| 账号页 | 本地快照 `accounts/*.json` | 切换器管理的账号 |
| 网关页「网关池账号」 | 控制台 API `/api/accounts` | 网关认为可用的上游账号 |
| 网关页「网关库」 | 直读 `zcode2api.db` | 历史累积（OAuth 授权留下的） |

网关 v1.6.6 **没有删除账号的 API**（密钥才有 `DELETE /api/keys/{id}`），所以应用层无法在删本地快照时顺手清网关。清理只能去控制台手动删，或（需用户明确授权）直接改数据库。

**顺带修的真问题**：网关池账号查询失败被前端 `Promise.allSettled` 静默吞掉，显示成「暂无账号」——**用空列表伪装成了正常状态**。已改为界面显示错误原因。

#### 问题 6：账号切换与 API 网关「很混乱」

**现象**：三处账号信息互相矛盾；切换账号后 IDE 调用失败（网关池空，没有上游账号）。

**根因**：两套存储之间只有一个手动「导入本机登录态」的断点。切换只改 ZCode 登录态，网关完全不知道。

**修法**（用户选的「全套统一」）：

1. **切换后自动同步**：`account_switch` 的两个成功出口（含 alreadyActive）与 `account_rollback` 后，后台 `spawn_gateway_sync` 调 `import-local`；
   - 成功 → `gateway:synced` + `gateway:accounts-changed`；
   - 失败 → `gateway:sync-failed{message}`；
   - 网关没运行 / 没装 → 静默跳过（**不强行拉起**，避免副作用）；
   - 设置 `gateway.syncOnSwitch`（默认开）可关。
2. **卡片显示同步状态**：当前账号显示「网关已同步 时间」或「网关未同步（切换到该账号后自动导入）」；手动导入发同一组事件，两边状态一致。
3. **显示不再撒谎**：网关池 / 密钥查询失败显示红色错误原因。
4. **文案纠偏**：设置页 `/v1 网关密钥` 明确写「不是管理密码」；网关库区写明「删本地账号不影响这里」。

### 9.4 阶段四：收尾与脱敏（12-06）

- 处理交接文档 A~D 项：遗留的「另存为」对话框（进程已退出，无副作用）、日志 ANSI 颜色码（`.with_ansi(false)`）、`set.languageHint` 中英文案（改为说明 `zs-cli --lang zh|en`，并注明库错误信息仍为中文）；
- 重跑完整基线，重建重启应用；
- **文档脱敏**：扫出 4 处真实邮箱 + 账号名 + 完整 user_id，统一打码（`l***@gmail.com` / `L***` / `40f5****-…`），保留 shortId 作为技术实证标识；
- 同步三份文档：`PROGRESS.md`（新增第二十章）、`zcode-switch-framework.md`（CLI / settings / 模块 / 事件 / 命令 / 401 语义 / 导入口径）、`AGENTS.md`（CLI 文案规则、验证基线补 `--lang en`）。

### 9.5 这一阶段的方法论总结

六个 bug 里，**五个是「界面显示与实际状态不一致」**：

| 类型 | 例子 | 共同点 |
|---|---|---|
| 成功被判成失败 | 删除不刷新 | 返回值契约不清 |
| 空值伪装成有值 | 8 个圆点 | 显示层做了兜底伪造 |
| 一类错误伪装成另一类 | 401 误报会话过期 | 错误语义没细分 |
| 失败伪装成空数据 | 网关池「暂无账号」 | 异常被静默吞掉 |
| 局部操作被误解为全局 | 删本地 ≠ 删网关 | 数据边界没在界面上说明 |

共同根因是：**系统里存在多个「真相」，但界面只展示了其中一个，且没有告诉用户它们的关系**。所以修复重点不是加功能，而是：

1. 把契约写死（`run()` 的返回值、401 的分类）；
2. 让失败可见（不吞异常、不伪造空态）；
3. 把数据边界写到界面上（网关库说明、同步状态）；
4. 用静态检查把这些契约锁住（`check.mjs` + 变异自测）。

---

## 10. 踩过的坑（平台与生态）

这些都是本机实测踩出来的，已写进 `AGENTS.md` 作为项目约定：

| 坑 | 表现 | 应对 |
|---|---|---|
| Git Bash 的 MSYS 路径转换 | `/list`、`/api/...` 这类前导斜杠参数被改写成 Windows 路径 | 调 Windows 工具用 `cmdkey //list`；脚本避免前导斜杠实参 |
| `env -u VAR prog` | 在 Git Bash 下静默不执行（退出码 0、无输出） | 验证「缺环境变量」用 `cmd //c "set VAR=& prog"` |
| Windows `fs::rename` | 可覆盖目标文件（`MOVEFILE_REPLACE_EXISTING`） | 原子写直接 `tmp + rename`，不用额外删除 |
| PowerShell / WMI 拥塞 | 子进程可能挂起 | 所有外部命令带 5 s 超时（`procutil.rs`） |
| `node --check` 判 ESM | 取决于同目录链上的 `package.json` | 临时副本验证时一并复制 `package.json` |
| `tauri-codegen` 写 asset | 应用运行时 `os error 5` | 跑 clippy/build 前先结束 `zcode-switch.exe` |
| 托盘原生菜单 | 拿不到前端响应式语言 | 改语言后调 `tray_refresh_language` 重建 |
| 数字/时间本地化 | 中文「万/亿」与英文 K/M/B 不同 | 用 `formatUnits` / `formatTime`，不直接 `toLocaleString('zh-CN')` |
| CLI 文案漏翻 | `--lang en` 与 `--json` 都会漏 | 禁止直接 `println!`，字面量必须进 `text.rs` 的 `EN` 表 |

---

## 11. 已知限制与未验证项

### 11.1 需要用户亲手验证（涉及真实外部动作）

按安全红线，以下功能我实现了但**没有真实执行**，需要用户在实机点一次：

| 功能 | 为什么不能代做 |
|---|---|
| 自动领取 / 到点领取 | 会真实向服务端发领取请求，动用户权益 |
| 托盘红点闪烁与「【新活动】」菜单 | 需要真实存在新活动 |
| 备份保存的完整流程 | 涉及用户口令与文件写入 |
| About 页诊断导出 | 导出含日志，需用户自己检查脱敏效果后删除 |
| `zs-cli kill` / `launch` | 会真实结束/启动 ZCode 进程 |
| 中继密钥跨切换保活 | 需要真实切换后再连远程控制 |
| 切换后自动同步网关 | 会动用户的网关账号池 |
| 浏览器登录差异导入 | 会动用户的网关授权 |

### 11.2 结构性限制

1. **网关没有删除账号的 API**：本地删除不会清网关；清理只能去控制台手动做。
2. **网关账号导入的信息不完整**：网关库只有加密 token 和 `OAuth-xxxx` label，没有 email、没有额度；导入后要切过去刷新一次才有额度。
3. **切换会中断 ZCode 会话**：这是原理决定的（必须杀进程让它重读登录态），无法做到「无感」。
4. **仓库不是 git**：无法逐行核对某些轮的 rustfmt 连带格式改动。
5. **只支持 Windows**：凭据管理器、进程枚举、托盘、开机自启都是 Win32 实现；跨平台需要另写一套。

### 11.3 上游依赖风险

- ZCode 客户端升级可能再改登录态格式或加密方案（4.1.2 已经改过一次）；
- 网关 v1.6.6 的 API 可能变；
- billing 接口是内部接口，字段可能调整。

对策：所有格式解析都集中在 `crypto.rs` / `session.rs` / `gateway.rs` 三个文件，变更时只改这三处；`diag_version_check` 能在客户端升级后第一时间发现。

---

## 12. 后续路线

| 优先级 | 事项 | 说明 |
|---|---|---|
| 高 | 用户实机验收第 11.1 节清单 | 功能正确性最后一道关 |
| 中 | 网关账号清理能力 | 若网关后续版本提供删除 API，接上；否则考虑「导出清单 + 引导控制台操作」 |
| 中 | 切换前的兼容性预检可视化 | `check_session` 已有，做成账号卡上的「ZCode 可接受」徽章 |
| 低 | 用量页图表增强 | 趋势线、按模型拆分 |
| 低 | 自动更新 | 当前是手动检查版本 |
| 低 | 跨平台 | 需要重写 Win32 相关模块 |

---

## 13. 附录

### 13.1 术语表

| 术语 | 含义 |
|---|---|
| 快照（snapshot） | 一份完整的登录态 + 账号元数据，存为 `accounts/<shortId>.json` |
| 热切换（hot） | 只结束 ZCode 的 agent 子进程，主窗口不动 |
| 完整切换（full） | 结束全部 ZCode.exe 并重启 |
| 网关（gateway） | 本机 zcode2api，给 IDE 提供 OpenAI/Anthropic 兼容接口 |
| 网关池 | 网关自己维护的上游账号集合（`/api/accounts`） |
| 网关库 | 网关的 SQLite 数据库 `zcode2api.db`，应用只读直读 |
| 网关密钥 | 控制台「密钥」页创建、给 `/v1` 用的 Bearer key |
| 管理密码 | `data/admin-password.txt`，登录网关控制台用 |
| 指纹（fingerprint） | JWT payload 里的 `user_id`，用于识别账号身份 |
| 采纳（adopt） | 把本机已有的、但本地没有快照的登录态存成账号 |
| 可撑天数 | 该账号剩余额度 ÷ 该账号最近 7 个完整天日均 |

### 13.2 关键文件索引

| 想了解什么 | 看哪个文件 |
|---|---|
| 项目约定、红线、验证基线 | `AGENTS.md` |
| 实证版实施框架（口径以此为准） | `zcode-switch-framework.md` |
| 逐轮开发记录、踩坑、决策 | `PROGRESS.md` |
| 凭据加密/解密 | `crates/zs-core/src/crypto.rs` |
| ZCode 冷启动验收规则 | `crates/zs-core/src/session.rs` |
| 切换与回滚 | `crates/zs-core/src/switcher.rs` |
| 额度与预测 | `crates/zs-core/src/quota.rs`、`predict.rs` |
| 网关 HTTP 客户端 | `crates/zs-core/src/gateway.rs` |
| 网关账号导入 | `crates/zs-core/src/gatewayimport.rs` |
| 网关库只读 | `crates/zs-core/src/gatewaydb.rs` |
| 活动策略 | `crates/zs-core/src/activity.rs` |
| 领取流程 | `crates/zs-core/src/claim.rs` |
| 诊断与脱敏 | `crates/zs-core/src/diag.rs` |
| Tauri 命令 | `src-tauri/src/commands.rs` |
| 后台调度 | `src-tauri/src/scheduler.rs` |
| 托盘与窗口 | `src-tauri/src/main.rs` |
| 前端状态与事件 | `ui/src/store.js` |
| 前端静态检查 | `ui/scripts/check.mjs`、`check.selftest.mjs` |

### 13.3 一句话记住这个项目

> **它不是在「管理账号」，而是在管理三份互相不知道对方存在的真相（ZCode 登录态、本地快照、网关账号池），并努力让它们说同一种话。**

