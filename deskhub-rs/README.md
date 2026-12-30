# DeskHub (Rust + Tauri 2 Workspace)

> Windows 10/11 多协议远程桌面与 Linux AI 运维工作台（全静态单文件零外部 DLL）+ 轻量化 Windows 被控端 `deskhub-agent` + 自建中继服务端 `deskhub-relay`。

## 工作区结构

- `crates/deskhub-domain`：领域模型、`OsType` / `ConnectionProtocol` 解耦、`ServerSettings`（兼容旧版 JSON）、25 项 RDP 断开原因码与防互踢重连规则。
- `crates/deskhub-win32`：Win32 DPAPI、Per-Monitor V2 多屏物理像素与同步无跳屏沉浸全屏定位、RDP 偶数分辨率归一化。
- `crates/deskhub-storage`：SQLite WAL、Schema v1–v5 幂等迁移、AES-256-GCM + DPAPI/主密码/恢复密钥凭据库与审计脱敏。
- `crates/deskhub-import-export`：偏好白名单原子导入导出、`.rdg` 解析与 DPAPI 解密、`.rdp` 无密码导出、CSV/JSON 冲突预览与 `.deskhubbk` 加密迁移包。
- `crates/deskhub-rdp`：嵌入式 **FreeRDP 3** 静态 C 桥接（NLA/CredSSP、RGBA32/GFX 脏矩形、`MS-RDPEDISP` 动态改分辨率、双向文本与 `CF_DIB` 图片剪贴板、截图与远程维护）。
- `crates/deskhub-ssh`：`russh` + `russh-sftp` 异步 SSH/PTY、强制主机密钥指纹确认、敏感命令拦截与无 Agent POSIX 资源监控。
- `crates/deskhub-ai`：OpenAI SSE 流式客户端、工具循环、Unified Diff 审批与写前漂移校验、双向脱敏。
- `crates/deskhub-krp`：KuKu Remote (KRP) 纯主控薄封装（强制禁用官方 `cloud` 与 `piv`，仅保留局域网直连 + 自建中继）。
- `crates/deskhub-web`：内嵌 Web 远程工作台与无头常驻服务。
- `crates/deskhub-runtime`：零 `tauri` 依赖的统一会话管理、资产目录树与事件总线。
- `apps/deskhub-tauri`：单文件 `DeskHub.exe` 主控端（Tauri 2 单 WebView2 + React 19 + Tailwind CSS 4 + `xterm.js` WebGL + WebCodecs H.264 硬解）。
- `apps/deskhub-agent`：单文件 `deskhub-agent.exe` 轻量化 Windows 专属被控端（零 WebView2、零官方云、按需 DXGI/GDI 抓屏、WASAPI 音频、Win10/Win11 双签名离线虚拟屏驱动、原生 Win32 托盘与一键系统服务）。
- `apps/deskhub-relay`：单文件 `deskhub-relay` 自建中继与内置 RFC 5389 UDP STUN 反射节点（零外部数据库，支持 Windows / Linux）。

## 本地构建与测试

```powershell
# 1. 拉取锁定版本的上游 kuku-remote 引擎到 reference-projects/kuku-remote
git clone --branch v0.1.9.057 --depth 1 https://github.com/KUkuvm/kuku-remote.git reference-projects/kuku-remote

# 2. 构建前端静态资源
pnpm --dir deskhub-rs/apps/deskhub-tauri/web install --frozen-lockfile
pnpm --dir deskhub-rs/apps/deskhub-tauri/web build

# 3. 通过 vcpkg 安装 FreeRDP 3 静态库（单文件零 DLL 发布）
cd deskhub-rs
vcpkg install --triplet x64-windows-static

# 4. 零警告 Clippy 与全量单元测试
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace

# 5. 构建全部单文件 Release 产物
cargo build --release -p deskhub-tauri -p deskhub-agent -p deskhub-relay
```
