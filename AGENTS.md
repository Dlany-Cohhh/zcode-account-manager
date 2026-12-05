# AGENTS.md — zcode-switch 项目约定

优先级低于用户全局规范（~/.zcode/AGENTS.md），仅补充本项目特有约束。

## 安全红线

- `accounts/`、`*.zbak`、`credentials`、token、管理密码**永不提交**；本仓库的数据目录在 `%APPDATA%\zcode-switch\`，与仓库隔离
- 测试不得写真实凭据副本；解密验证只读内存、输出仅指纹
- `ZCODE_SWITCH_DISABLE_SWITCH=1` 时切换/回滚必须拒绝（护栏，测试环境必设）

## 架构约定

- 业务逻辑只进 `crates/zs-core`；`src-tauri` 是薄外壳（commands/events/state），不放业务
- zs-core 不依赖 tauri；异步用 tokio；错误用 `ZsError`，不吞异常
- 与 buddy/quota/网关的字段口径以 `zcode-switch-framework.md`（实证版）为准，改口径先改文档
- 对外 JSON 字段保持 camelCase（与 buddy 快照/控制台 API 兼容）

## 平台坑（本机实测）

- Git Bash 会把 `/list`、`/api/...` 这类前导斜杠参数做 MSYS 路径转换：调 Windows 工具用 `cmdkey //list`，写脚本避免前导斜杠实参
- Windows `fs::rename` 可覆盖目标文件（std 已带 MOVEFILE_REPLACE_EXISTING），原子写用 tmp+rename 即可
- PowerShell 子进程一律带 5s 超时（WMI 拥塞会挂起）
- `env -u VAR prog` 在本机 Git Bash 下会静默不执行命令（退出码 0、无输出）；验证「缺环境变量」的行为用 `cmd //c "set VAR=& prog"`
- `node --check` 判定 `.js` 是否 ESM 取决于同目录链上的 `package.json`：临时副本里验证要一并复制 `package.json`

## 界面文案（i18n）

- **禁止在 `.vue` / `store.js` 里写死中文文案**：一律走 `ui/src/i18n.js` 的 `t('key')`，中英两张表必须同步加 key（`zh` 缺 key 会回退成 key 名，`en` 缺 key 会露出中文）
- 数字/时间不要直接 `toLocaleString('zh-CN')`：用 `formatTime` / `formatUnits` / `dateLocale()`，中文万·亿与英文 K·M·B 不同
- 原生 UI（托盘菜单）拿不到前端的响应式语言，改语言后必须调 `tray_refresh_language` 重建菜单
- 上游数据（账号名、活动名、状态枚举）不翻译；状态枚举只在 `status.*` 有译名时翻译，否则原样透出

## CLI 文案

- `zs-cli.rs` 里不许直接 `println!`：输出一律走 `say!` / `prompt!` / `msg!`，否则 `--lang` 与 `--json` 都会漏
- CLI 自己的每个中文字面量（含 `///` 帮助文本）都必须登记在 `crates/zs-core/src/bin/zs-cli/text.rs` 的 `EN` 表（按 UTF-8 字节序排序）；`text.rs` 的单测会扫描 `zs-cli.rs` 强制这两条
- 只翻 CLI 自己的输出：`zs-core` 库返回的错误信息仍是中文，不在这里改口径

## 验证基线

- 每次改动：`cargo test` + `cargo clippy --all-targets -- -D warnings`（core）
- 前端：`npm run typecheck` + `npm run build`（`typecheck` 是真实静态检查 `ui/scripts/check.mjs`：命令/参数/事件与 Rust 对账、i18n 对齐、模板未定义变量、写死中文；改过检查脚本后跑 `npm run typecheck:selftest`）
- 端到端只读验证：`zs-cli --lang en status / list / quota`（quota 会真实请求 billing，一次即可；`--lang` 放在子命令前后都可以）
