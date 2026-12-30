# DeskHub

Windows 10/11 原生多协议远程桌面与 Linux AI 运维工作台——**纯 Rust 核心 + FreeRDP 3 + russh/SFTP + Pi AI + KuKu Remote (KRP) + 自研轻量化 Windows 被控端与自建中继**，全静态单文件、零外部 DLL、零 `.NET` 依赖。

![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange) ![Tauri](https://img.shields.io/badge/Shell-Tauri%202%20%2B%20React%2019-blue) ![Single File](https://img.shields.io/badge/Release-Single%20EXE%20(0%20DLL)-brightgreen) ![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-lightgrey)

---

## 三件套单文件交付物

| 产物 | 体积（参考） | 依赖 | 定位 |
|---|---:|---|---|
| `DeskHub-Windows-x64.exe` | ~21.5 MB | 零外部 DLL（全静态 CRT + FreeRDP 3） | 主控端工作台（Windows RDP / Linux SSH+SFTP+AI / KRP 远控 / 内置 Web 工作台） |
| `deskhub-agent-Windows-x64.exe` | ~7.0 MB | 零外部 DLL、零 WebView2、零官方云 | 轻量化 Windows 专属被控端（DXGI+GDI 抓屏、NVENC/MFT/QSV 硬编、WASAPI 音频、Win10/Win11 离线虚拟屏、原生托盘与一键系统服务） |
| `deskhub-relay-Windows-x64.exe` / `deskhub-relay-Linux-x86_64` | ~1.9 MB | 零数据库、零外部依赖 | 自建端到端加密盲转发中继与 P2P 打洞信令节点（内置 UDP STUN 与分享码生成） |

---

## 核心能力一览

### 1. 多协议统一主控台（`DeskHub.exe`）
- **Windows RDP（嵌入式 FreeRDP 3）**：原生二进制脏矩形与 GFX 高速渲染、动态分辨率、双向文本与 `CF_DIB` 图片剪贴板、中文 IME 锚点跟随、RD Gateway、25 项断开原因中文映射、防互踢重连策略、一键截图与远程维护指令、外部 `mstsc.exe` 兜底。
- **Linux SSH + SFTP + Pi AI 运维**：无 Agent 实时资源折线图 + `xterm.js` WebGL 终端（跨包 UTF-8、OSC 7/1337 路径同步）+ 双栏 SFTP 分片传输 + Pi AI 运维助手（只读/协同/自动三级安全模式、Unified Diff 审批、写前 SHA-256 漂移校验与一键回滚、高危命令拦截）。
- **KuKu Remote (KRP) 局域网与自建远控**：强制禁用官方云通道与 PIV，专注局域网 UDP 自动发现直连与自建中继 9 位设备码穿透（支持 IPv4/IPv6 双栈 P2P 与零断线热升级）、WebCodecs H.264/YUV444 硬解、默认动态窗口/全屏分辨率自适应、远程虚拟显示器管理、远端音频与防回环剪贴板。
- **内置 Web 远程工作台**：支持一键开启内网/公网浏览器直访与无头模式常驻。
- **现代交互体验**：融合多标签无边框标题栏（活动会话控制按钮收纳至顶栏，全屏零遮挡）、浮窗式服务器目录抽屉、四模式拖拽分屏、拆出不断线独立窗口、多屏精准不跳屏沉浸全屏（`F11` / `Ctrl+Alt+Shift+F`）、深/浅/跟随系统原生双主题。

### 2. 轻量化 Windows 被控端（`deskhub-agent.exe`）
- **纯被控零冗余**：无主控界面、无 WebView2、无官方云通道、关闭远程终端与端口映射攻击面。
- **按需零占用**：无人连接时抓屏与 WASAPI 音频自动休眠；有控制端接入时立即唤醒 DXGI 1.2 + Media Foundation / NVENC / QSV 硬件编码与 24kHz 立体声 IMA-ADPCM 环回音频。
- **Win10 + Win11 双版本离线虚拟显示器**：内嵌 Win10（`24.12.24`）与 Win11（`26.12.3`）签名版 `MttVDD` 驱动，自动按系统版本号匹配，无显示器主机彻底告别黑屏/白屏。
- **纯原生 Win32 托盘 + 一键 Windows 系统服务**：Session 0 守护进程自动在活动控制台拉起 `SYSTEM` 工作进程，完整支持开机登录前 Winlogon 远控、UAC 提权穿透与 `SendSAS`（`Ctrl+Alt+Del`）。

### 3. 自建中继服务端（`deskhub-relay`）
- 单文件运行（支持 Windows / Linux），无需数据库；内置 RFC 5389 UDP STUN 反射、常量时间 Access Key 校验与防暴破限流、持久化 Ed25519 节点公钥，启动即输出可直接导入 DeskHub 的 `kuku-relay://v1/...` 分享码。

---

## CI/CD 与版本发布

- **日常提交（CI）**：[`.github/workflows/ci.yml`](./.github/workflows/ci.yml) 在每次向 `main` 推送或发起 PR 时自动执行前端构建、架构铁律校验、零警告 `cargo clippy` 与全量单元测试，**不会触发 Release 发布**。
- **正式发布（Tag Release）**：[`.github/workflows/release.yml`](./.github/workflows/release.yml) **仅在推送 `v*` 格式标签时自动触发**（例如 `git tag v2.0.0 && git push origin v2.0.0`），自动完成全量测试、Windows 三件套 + Linux 中继全静态编译、PE 导入表零外部 DLL 审计与 `SHA256SUMS.txt` 生成，并将全部产物发布到 GitHub Releases 页面。

---

## 快速本地构建

详见 [deskhub-rs/README.md](./deskhub-rs/README.md)。

## 许可

个人学习与自用。
