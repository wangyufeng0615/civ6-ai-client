# h2o 文明6外接 AI 客户端 (civ6-ai-client)

面向 Windows 单人《文明 6》（Steam DX11，风云变幻 XP2）的开源 Rust 原生薄客户端。本仓库以 **MIT 协议**完全公开客户端源码，方便玩家和开发者审计本地行为。

客户端仅负责本地游戏状态读取与受控指令执行，不包含任何大模型 Prompt、战略算法、计费逻辑或私密凭据；云端 AI 大脑与多文明决策运行在独立闭源服务端。

## 玩家内测快速上手

1. **下载客户端**：访问 [https://civ6.wangyufeng.org](https://civ6.wangyufeng.org) 下载最新已签名的 Windows 单文件客户端。
2. **启动单人游戏**：在客户端里点「一键启动《文明 6》」（以 **DirectX 11** 打开），进入或读取任意单人存档（不支持多人联机）。客户端每次启动游戏前会自动把 `%LOCALAPPDATA%\Firaxis Games\Sid Meier's Civilization VI\AppOptions.txt` 里的 `EnableTuner` 改成 `1`（原文件备份为同目录 `AppOptions.txt.h2o-backup`）；如果游戏是从 Steam 直接打开的或开关没生效，面板会提示原因，点「关闭游戏并重新启动」即可。
3. **填写邀请码并开跑**：打开客户端，填入内测邀请码（或填写自己的 API Key 使用 BYOK 模式），选择要交给外部 AI 接管的非人类文明席位，点击开始托管即可。
4. **随时接管或退出**：点击窗口右上角 `×` 会最小化到系统托盘避免误杀对局；在托盘右键或面板内点击「停止托管 / 退出」会立即卸载原生 Hook，把对应文明无缝交回游戏原版 AI。

### 支持哪些游戏版本

| 版本 | 状态 |
| :--- | :--- |
| Steam 正版 + 已更新到最新版本 + 拥有「风云变幻」（Gathering Storm）DLC，以 **DirectX 11** 启动 | ✅ 支持 |
| Steam 测试分支（beta branch）、回退到旧版本、DirectX 12 模式 | ❌ 不支持（游戏文件校验不通过，客户端会拒绝连接） |
| Epic 版、WeGame 版、Xbox / PC Game Pass（XGP）版、Mac / Linux 版 | ❌ 暂不支持（游戏程序文件与 Steam 版不同） |
| 只有本体或只有「迭起兴衰」、没有「风云变幻」 | ❌ 不支持 |
| 多人联机、热座 | ❌ 永久不支持（安全硬锁） |

不确定自己是哪种情况：打开客户端点右上角「复制诊断信息」，里面的「CivilizationVI.exe 校验」和「GameCore_XP2 校验」两行都显示「匹配」就说明版本没问题。显示「不匹配」时，先在 Steam 里右键《文明 6》→ 属性 → 已安装文件 → 验证游戏文件完整性，并确认测试版那一栏选的是「无」。

### 杀毒软件拦截怎么办

客户端需要连接游戏进程来读取局面、执行电脑文明的操作，这一步和游戏 Mod 工具、修改器的技术原理类似，所以 360、火绒、腾讯电脑管家、Windows 安全中心有时会误报或静默拦截。典型表现是：点了开始托管后报「连接游戏进程失败」、客户端闪退，或者客户端文件被直接删掉。

1. **Windows 首次打开提示**：出现「Windows 已保护你的电脑」时，点「更多信息」→「仍要运行」。
2. **Windows 安全中心**：病毒和威胁防护 → 管理设置 → 排除项 → 添加或删除排除项 → 添加「文件夹」，选客户端 exe 所在的文件夹；如果文件已被隔离，到「保护历史记录」里找到它点「允许」或「还原」。
3. **火绒**：防护中心 → 信任区 → 添加文件夹，选客户端所在文件夹；若已被隔离，在「隔离区」里恢复并勾选添加信任。
4. **360 安全卫士 / 360 杀毒**：木马查杀 → 信任区 → 添加目录；若已被隔离，在「恢复区」里恢复。弹出拦截窗口时选「允许本次操作」并勾选「不再提醒」。
5. **腾讯电脑管家**：病毒查杀 → 信任区 → 添加目录；被隔离的文件在「隔离区」恢复。
6. **以管理员身份运行**：如果《文明 6》是以管理员身份启动的（或者 Steam 是以管理员运行的），客户端也必须右键「以管理员身份运行」，否则会因为权限不对等连不上游戏。

放行后需要完全退出客户端（托盘右键「安全退出」）再重新打开。客户端是开源的，担心安全可以直接审计本仓库源码；发布版 exe 带有 Ed25519 签名的更新清单。

### 遇到问题怎么反馈

报错提示会尽量用中文说明原因和下一步怎么做。解决不了时，点客户端右上角或报错条上的「复制诊断信息」，直接粘贴到内测群。诊断信息只包含客户端版本、系统版本、游戏版本校验结果、当前对局状态和最近 80 行日志，**不含邀请码和 API Key**。完整日志在 `%LOCALAPPDATA%\h2o-civ6-ai\client.log`。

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
