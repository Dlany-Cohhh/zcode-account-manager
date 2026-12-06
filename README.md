# zcode-switch / zcode-account-manager

**Windows 桌面工具：管理 ZCode 多账号登录态、实时额度看板，并联动本机 zcode2api 网关。**

A Windows desktop app for managing multiple ZCode accounts — encrypted snapshots, one-click switching with rollback, live quota dashboard, and integration with a local `zcode2api` gateway.

> 非官方项目。与智谱 / Z.ai / ZCode 官方无关，不修改客户端本体，不绕过任何授权机制。使用前请阅读[免责声明](#免责声明)。

---

## 界面预览

> 以下截图全部使用前端内置的演示数据（`ui/src/api.js` 的浏览器预览 mock），**不含任何真实账号、邮箱或凭据**。

| 仪表盘 | 账号管理 |
| --- | --- |
| ![仪表盘](docs/screenshots/dashboard.png) | ![账号管理](docs/screenshots/accounts.png) |

| 用量统计 | 设置 |
| --- | --- |
| ![用量统计](docs/screenshots/usage.png) | ![设置](docs/screenshots/settings.png) |

---

## 它解决什么问题

ZCode 把登录态加密存在 `%APPDATA%\...\credentials.json` 里。手工换号的真实流程是：备份文件 → 覆盖 → 杀掉所有 `ZCode.exe` → 重启 → 祈祷新登录态被接受。只要密文格式差一个字段，客户端就会判定「OAuth 会话损坏」并**清空全部会话键**，两个账号一起登出。

这个工具把整条链路产品化：

- **快照**：把当前登录态存成带元数据的账号快照，可命名、删除、导出；
- **切换**：一键热切换（只结束 agent 子进程）或完整切换，失败自动回滚；
- **额度**：直连 billing 接口，看剩余额度、今日消耗、可撑天数；
- **网关**：发现 / 接管 / 启动本机 zcode2api，切换后自动把当前登录态同步进网关账号池；
- **兜底**：加密备份导出、脱敏诊断导出、无界面 CLI。

---

## 功能

### 账号与切换

- 账号快照的保存、重命名、删除、单个/批量导出
- 热切换（`hot`，只结束 `ZCode.exe` 的 agent 子进程）与完整切换（`full`）
- 切换前整目录备份到 `.last/`，失败自动回滚
- 首次启动自动采纳本机已有登录态，账号页不会是空的
- 压缩前预判「ZCode 会不会接受这份登录态」，不接受就提前说明原因

### 额度

- 直连 `billing/current` 与 `billing/balance`，复刻客户端身份头
- 逐账号并发 2、间隔 800 ms，避免触发风控
- 每日聚合 120 天，与 buddy 的数据格式同构
- 可撑天数预测：该账号剩余额度 ÷ 该账号最近 7 个完整天的日均
- 低额度提醒、定时轮询（默认 5 分钟）

### 网关（zcode2api）

- 状态 / 版本 / 端口发现（读 `data/ports.json`，不写死端口）
- 接管已运行实例（校验 pid ↔ exe 路径）或自行启动
- 账号池查看、「导入本机登录态」、切换后自动同步
- 网关密钥的查看 / 创建 / 删除
- 用量统计、日志尾部、网关库只读快照
- OpenAI / Anthropic 兼容接入地址一键复制
- 区分「网关密钥无效」与「控制台会话过期」两类 401

### 活动与领取

- 后台活动探测（默认关闭，可在设置里开）
- 自动领取 / 到点自动领取（默认关闭）
- 托盘新活动提示与红点闪烁
- 验证码浮层

### 其他

- 中英双语（界面 / 托盘 / CLI `--lang`），中英各 404 个文案 key
- 系统托盘、开机自启、关闭到托盘
- 无边框窗口，启动不弹控制台
- 20 个子命令的 headless CLI，支持 `--json`
- 加密备份 `.zbak` 只导出（不提供导入）
- 脱敏诊断导出（JWT、长串、邮箱、账号 id 一律打码）

---

## 架构

```
┌──────────────────────────────────────────────────────┐
│ ui/  Vue 3 + Vite + Pinia + vue-router               │
│ 6 页面：Dashboard / Accounts / Gateway / Usage /      │
│         Settings / About                             │
└──────────────────────┬───────────────────────────────┘
                       │ Tauri IPC（invoke / event）
┌──────────────────────▼───────────────────────────────┐
│ src-tauri/  薄外壳                                    │
│ main.rs（窗口/托盘）· commands.rs（56 命令）          │
│ state.rs（装配）· scheduler.rs（后台循环）            │
└──────────────────────┬───────────────────────────────┘
                       │ 直接函数调用
┌──────────────────────▼───────────────────────────────┐
│ crates/zs-core/  业务核心（纯库，不依赖 tauri）        │
│ 账号：store / switcher / session / crypto / fingerprint│
│ 额度：quota / predict                                 │
│ 网关：gateway / gatewaydb / gatewayimport             │
│ 活动：activity / claim / risk                         │
│ 支撑：paths / settings / backup / diag / autologin …  │
└──────────────────────┬───────────────────────────────┘
                       │ 文件 / 进程 / HTTP
    ZCode 客户端 · zcode.ai billing · 本机 zcode2api 网关
    Windows 凭据管理器（CredReadW）
```

**设计约束**

- 业务逻辑只进 `zs-core`，`src-tauri` 只做参数校验与序列化；
- `zs-core` 不依赖 tauri，所以同一套逻辑能同时给 GUI 和 CLI 用；
- 不引数据库：单用户 120 天数据 < 1 MB，原子 JSON 足够，还能直接复用 buddy 的快照与聚合格式。

更多细节见 [架构与实现总览](zcode-switch-summary-2026-12-06.md) 与 [实证版实施框架](zcode-switch-framework.md)。

---

## 目录结构

```
zcode-switch/
├─ Cargo.toml                    # workspace：zs-core + src-tauri
├─ crates/zs-core/               # 业务核心 + CLI
│  ├─ src/                       # 24 个模块
│  └─ src/bin/zs-cli.rs          # 20 个子命令
│     src/bin/zs-cli/text.rs     # CLI 文案表（中英同步，单测强制）
├─ src-tauri/                    # Tauri 2 外壳
│  ├─ src/{main,commands,state,scheduler}.rs
│  └─ tauri.conf.json
└─ ui/                           # Vue 3 前端
   ├─ src/views/                 # 6 个页面
   ├─ src/components/            # 9 个组件
   └─ scripts/check.mjs           # 契约检查（命令/事件/i18n 对账）
```

---

## 快速开始

### 前置

- Windows 10 / 11
- Rust 工具链（stable）
- Node.js 18+ 与 npm
- ZCode 客户端（已登录至少一个账号）
- 可选：本机 `zcode2api` 网关（不装则网关相关功能显示未运行）

### 构建

```bash
# 1. 前端
cd ui
npm install
npm run build          # 产出 ui/dist

# 2. 后端 + 外壳
cd ..
cargo build --workspace --release

# 产物
# target/release/zcode-switch.exe
```

### 运行

双击 `zcode-switch.exe`。首次启动会检测本机登录态并提示采纳为账号。

### CLI

```bash
zs-cli status                    # 当前登录态与指纹
zs-cli list                      # 账号列表
zs-cli capture 工作主号           # 保存当前登录态为快照
zs-cli use <shortId>             # 热切换
zs-cli use <shortId> --full --force
zs-cli quota                     # 刷新并显示额度（会真实请求 billing）
zs-cli use <shortId> --lang en   # 英文输出
zs-cli list --json               # JSON 输出
```

完整子命令：

```
status / list / capture / use / quota / claim-preview / rename / delete
rollback / kill / launch / behavior / setpath / diagnose
backup-export / buddy-import
gateway-status / gateway-accounts / gateway-import-local / gateway-adopt
```

---

## 数据与隐私

- 所有数据存放在 `%APPDATA%\zcode-switch\`，**不在仓库目录内**；
- 不收集、不上传任何账号信息；除 zcode.ai 的 billing / changelog 与本机网关外，不发起外部请求；
- 登录态只以客户端已有的加密形式保存（`enc:v1` / `enc:v2:os` / `enc:v2:env`），不落明文；
- 解密只在内存中进行，日志与诊断导出只输出指纹与脱敏后的字段；
- 「导出诊断日志」会二次脱敏：JWT、≥32 位连续串、邮箱、账号 id 中段一律打码。

**不要**把 `%APPDATA%\zcode-switch\` 下的任何文件、`*.zbak` 备份或网关的 `data/` 目录提交到仓库。

---

## 安全护栏

- `ZCODE_SWITCH_DISABLE_SWITCH=1` 时，所有切换与回滚命令直接报错；
- 该变量用于 CI 与「在 ZCode agent 会话内运行」的场景，防止把自己所在的进程杀掉；
- 本项目的单元测试用可注入的 `ProcessBackend` + `FakeBackend`，不结束真实进程；
- 结束进程前会校验 pid 与 exe 路径，避免误杀同名进程。

---

## 开发

```bash
# 后端
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 前端（不是 TypeScript 类型检查，而是契约检查）
cd ui
npm run typecheck           # 命令/参数/事件/i18n 对账
npm run typecheck:selftest  # 检查脚本自身的变异测试
npm run build
```

`npm run typecheck` 会强制：

- 前端调用的每个命令名在 `commands.rs` 里存在；
- 后端发出的每个事件在前端都有监听；
- 中英文案 key 完全对齐；
- `.vue` / `store.js` 里没有写死的中文；
- `store.run()` 的「成功返回非 null」契约不被破坏。

平台已知坑与项目约定见 [AGENTS.md](AGENTS.md)。

---

## 已知限制

- 仅支持 Windows（凭据管理器、进程枚举、托盘、开机自启均为 Win32 实现）；
- 切换账号必然中断 ZCode 会话——这是原理决定的，客户端必须重读登录态；
- 网关 v1.6.6 没有删除账号的 API，从应用里删账号不会删网关账号池；
- 网关库里的历史账号只有加密 token 和 OAuth label，没有邮箱与额度，导入后需切换过去刷新一次。

---

## 文档

| 文档 | 内容 |
|---|---|
| [zcode-switch-summary-2026-12-06.md](zcode-switch-summary-2026-12-06.md) | 架构、核心机制、功能地图、开发记录 |
| [zcode-switch-framework.md](zcode-switch-framework.md) | 实证版实施框架（凭据格式、接口口径、切换验收规则） |
| [AGENTS.md](AGENTS.md) | 项目约定、安全红线、验证基线、平台坑 |

---

## 免责声明

- 本项目为个人工具，**非官方产品**，与智谱、Z.ai、ZCode 无关；
- 不修改 ZCode 客户端本体，不破解授权，不提供任何账号或额度；
- 账号切换依赖客户端自身对登录态的读取逻辑，客户端升级可能导致失效；
- 使用本工具产生的任何后果（包括但不限于登录态损坏、账号异常、服务条款风险）由使用者自行承担；
- 请仅管理你本人拥有并有权使用的账号。

---

## 许可证

[MIT](LICENSE)

本项目的 `zs-core` 与外壳代码为 MIT。它可选的配套网关 [zcode2api](https://github.com/7sen1ot/zcode2api) 为 Apache-2.0，本项目**不随附**该二进制，由用户自行安装。
