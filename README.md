# h2o 文明6外接 AI 客户端 (Native Rust Windows Thin Client)

> 本客户端现已采用 **Rust 原生桌面端**重构（独立 Edge WebView2 窗口 + Windows 系统托盘 + 零黑框弹窗 + 编译期 AES-256-GCM 内存资源库 + DPAPI 本地凭据加密），仅负责本地单人《文明 6》DX11 通信与受控执行；所有 AI 决策、战略规划、Prompt 与计费逻辑均运行在云端 `civ6-ai-server`。

## 核心特性与安全边界

- **原生桌面软件体验**：独立 Edge WebView2 主窗口与 Windows 系统托盘（点击 `×` 最小化到托盘防误杀对局，右键支持一键唤起、停止托管、打开网页战报与安全退出），单实例防多开并自动唤起已有窗口，冷启动 < 100 ms，零 `%TEMP%\_MEI*` 解压污染。
- **防逆向与凭据保护**：
  - `rust-client/build.rs` 在编译期将全部 15 个运行资源（Frida JS Hook、版本 Profile JSON、Lua 脚本、前端模板）去注释压缩并加密封装进 AES-256-GCM 内存库，明文永不落盘。
  - 本地保存的邀请码使用 Windows DPAPI（`CryptProtectData` / `CryptUnprotectData`）加密存储于 `%LOCALAPPDATA%\h2o-civ6-ai\settings.json`。
  - 自动更新校验离线 Ed25519 签名与流式 SHA-256，仅允许 HTTPS 下载并拒绝降级。
- **Fail-Closed 本地防火墙 (`rust-client/src/rpc_guard.rs`)**：严格 17 个白名单 RPC 方法，硬拒绝任意 Lua/JS/Shell 执行，硬屏蔽多人联机与玩家本人席位，并确保断开连接或退出时立即释放原生 Hook 交回原版 AI。
- **无内置游戏版权文本**：所有中文文明/科技/建筑名均通过 Windows 内置 `winsqlite3.dll` 直接读取玩家本地 Steam《文明 6》缓存。

## 开发与测试

```powershell
# 运行 Rust 单元测试与集成测试
cd rust-client
cargo test

# 运行跨语言契约与真实服务端端到端测试
cd ..
python -m unittest discover -s tests -v

# 编译正式发布版并签发 manifest.json
python scripts/build_release.py
```
