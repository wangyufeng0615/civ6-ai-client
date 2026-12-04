# h2o 文明6外接 AI 客户端 (civ6-ai-client)

面向 Windows 单人《文明 6》（Steam DX11，风云变幻 XP2）的开源 Rust 原生薄客户端。本仓库以 **MIT 协议**完全公开客户端源码，方便玩家和开发者审计本地行为。

客户端仅负责本地游戏状态读取与受控指令执行，不包含任何大模型 Prompt、战略算法、计费逻辑或私密凭据；云端 AI 大脑与多文明决策运行在独立闭源服务端。

## 玩家内测快速上手

1. **下载客户端**：访问 [https://civ6.wangyufeng.org](https://civ6.wangyufeng.org) 下载最新已签名的 Windows 单文件客户端。
2. **启动单人游戏**：在客户端里点「一键启动《文明 6》」（以 **DirectX 11** 打开），进入或读取任意单人存档（不支持多人联机）。客户端每次启动游戏前会自动把 `%LOCALAPPDATA%\Firaxis Games\Sid Meier's Civilization VI\AppOptions.txt` 里的 `EnableTuner` 改成 `1`（原文件备份为同目录 `AppOptions.txt.h2o-backup`）；如果游戏是从 Steam 直接打开的或开关没生效，面板会提示原因，点「关闭游戏并重新启动」即可。
3. **填写邀请码并开跑**：打开客户端，填入内测邀请码（或填写自己的 API Key 使用 BYOK 模式），选择要交给外部 AI 接管的非人类文明席位，点击开始托管即可。
4. **随时接管或退出**：点击窗口右上角 `×` 会最小化到系统托盘避免误杀对局；在托盘右键或面板内点击「停止托管 / 退出」会立即卸载原生 Hook，把对应文明无缝交回游戏原版 AI。

> 提示：长时间（例如 80 回合以上）连续压测或超大地图对局时，《文明 6》DX11 引擎自身内存占用可能缓慢上升，建议每隔几十回合存档并重启一次游戏进程。

## 安全边界与隐私说明（供审计）

- **单人模式硬锁**：所有查询与执行接口在本地硬校验 `not GameConfiguration.IsAnyMultiplayer()`，多人游戏立即拒绝连接。
- **绝不操作玩家席位**：原生 Hook (`assets/hooks/native_control.js`) 与本地执行器 (`rust-client/src/local_executors.rs`) 硬校验 `not p:IsHuman()` 与 `player_id != Game.GetLocalPlayer()`，不修改本地人类玩家字段。
- **Fail-Closed 本地 RPC 白名单**：`rust-client/src/rpc_guard.rs` 仅放行 17 个固定语义的本地方法，硬拒绝任何远端任意 Lua、JS 或 Shell 执行请求。
- **版本强校验**：附加 `GameCore_XP2_FinalRelease.dll` 与 `CivilizationVI.exe` 前校验文件 SHA-256、镜像大小及关键函数入口字节，不匹配则拒绝注入。
- **零游戏版权文本内置**：中文文明、科技、建筑与单位名称通过 Windows 系统自带 `winsqlite3.dll` 直接读取玩家本地 Steam《文明 6》缓存。
- **凭据与更新安全**：
  - 本地保存的邀请码经 Windows DPAPI（`CryptProtectData`）加密后写入 `%LOCALAPPDATA%\h2o-civ6-ai\settings.json`。
  - 自动更新校验离线 Ed25519 公钥签名与流式 SHA-256，仅允许 HTTPS 且拒绝降级。
  - 本地观战面板仅监听 `127.0.0.1`，启用随机 CSP Nonce、Host/Origin 校验与 CSRF Token 防护。

## 仓库结构

- `rust-client/`：正式发布的 Windows 原生桌面客户端（Edge WebView2 + 系统托盘 + `frida-core` 静态链接 + 编译期 AES-256-GCM 内存资源库）。
- `assets/spectator_ui.html`：本地控制台页面。
- `assets/hooks/`：按 Steam 构建版本校验的 Frida Hook 脚本与校验 Profile。
- `assets/lua_ops/`：固定只读 FireTuner 状态快照脚本。
- `tests/`：编译后的 Rust 客户端对接真实 `civ6-ai-server` 的端到端测试。
- `scripts/build_release.py`：编译、加固校验并签发 `manifest.json` 的发布脚本（版本号读自 `rust-client/src/lib.rs`）。

`assets/` 下的文件在编译期由 `rust-client/build.rs` 压缩并加密嵌入可执行文件。

## 本地开发与构建

需要 Windows 10/11 (x86_64)、Rust MSVC 工具链 (`x86_64-pc-windows-msvc`)、Edge WebView2 Runtime；发布签名和端到端测试另需 Python 3.11+ 与 `cryptography`：

```powershell
# 1. 运行 Rust 单元测试与集成测试
cd rust-client
cargo test

# 2. 运行对接真实服务端的端到端测试（需要同级目录有 civ6-ai-server）
cd ..
python -m unittest discover -s tests -v

# 3. 编译 Release 单文件二进制（如设置 CIV6_RELEASE_PRIV_KEY 环境变量则同时签发 manifest.json）
python scripts/build_release.py
```

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
