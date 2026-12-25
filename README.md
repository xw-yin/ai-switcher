# AI Switcher

基于 **Rust + GPUI** 构建的轻量级 macOS 账号切换与额度监控工具，专注支持 **Codex** 与 **Antigravity**。

## 功能
- **Codex**：OAuth PKCE 浏览器登录授权、捕获当前 `~/.codex/auth.json`、根据服务端实际窗口显示免费及付费账号额度（5h、周、月等）与重置倒计时、一键切号并安全重启新版 `ChatGPT.app` / `Codex.app`
- **Antigravity**：独立检测 App/IDE 本地登录凭据，并通过官方 CLI（`agy usage --json`，需要 1.5.28+，用于同时核验登录邮箱）获取实际模型额度、macOS Keychain 与 `state.vscdb` 凭证管理、一键登录新账号与切换重启
  - Antigravity / IDE：在账号列表顶部展开「CLI 使用指南」，按提示安装或更新[官方 CLI](https://antigravity.google/docs/getting-started/?tab=cli)，复制 `agy login` 登录对应账号并点击底部「刷新」。安装、更新和退出账号均由用户主动操作；桌面 App 和 IDE 分别校验自身登录邮箱；只有与 CLI 登录邮箱一致的账号才会刷新额度（同一账号在两端共用一次查询）；免费及 AI Plus 的每周额度与 Pro/Ultra 的不同窗口独立显示。CLI 无法确认 App 或 IDE 进程内部的会话状态，不会把其他账号额度写入当前账号。不再调用非公开语言服务接口或提取其访问令牌。
- **自动刷新**：默认每 1 分钟，可在窗口底部自定义 1–1440 分钟间隔并暂停/恢复；设置重启后保留，关闭窗口仍遵循设置，暂停不影响手动刷新，正在进行的刷新会正常结束。
- **导入导出**：支持导出私有权限 JSON 备份，支持导入原生备份、Codex 扁平数组格式及单账号 `auth.json`
- **菜单栏常驻**：实时显示 `CX xx% · AG xx%`，左键直达主窗口、右键快捷菜单，关闭窗口后按设定间隔静默轮询（可停止）
- **在线更新**：在主窗口底部点击「检查更新」，应用会查询此仓库的最新正式 GitHub Release。Windows 安装版可在应用内下载、校验 SHA-256 并启动安装程序。Windows 便携版、macOS 和 Linux 会在浏览器中打开对应安装包的下载地址。

## 本地构建
```bash
cargo test
./scripts/bundle-macos.sh --package
```

## 发布多渠道安装包
发布正式版前，先同步更新 `Cargo.toml` 和 `Cargo.lock` 中的应用版本，并使用对应的 `v<版本号>` 标签，确保应用能匹配 Release 中的安装包。

推送 `v*` 标签或在 GitHub Actions 手动触发 `Build & Release`（支持 `stable` / `beta` / `nightly` 渠道），自动产出：
- `macOS Apple Silicon (arm64)` — `.dmg` & `.zip`
- `macOS Intel (x86_64)` — `.dmg` & `.zip`
- `macOS Universal` — `.dmg` & `.zip`
- `Windows x86_64` — NSIS 安装程序与便携 `.zip`
- `Linux x86_64` — `.tar.gz`
- `SHA256SUMS.txt` 与 Homebrew Cask (`ai-switcher.rb`)
