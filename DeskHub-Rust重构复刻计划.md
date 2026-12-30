# DeskHub 脱离 .NET 重构复刻计划（Rust 内核 + Tauri 2 → 未来演进 GPUI）

> **文档状态**：初版定稿（Windows 独占路线）  
> **参考基线**：当前 `.NET 10 + WPF` 版本 `feature/linux-ssh` 分支（约 30,000 行生产代码 + 8,000 行测试，版本号 `1.0.0.18`）  
> **核心目标**：彻底脱离 .NET 运行时依赖，面向 Windows 10/11 实现**更小体积（~25–30MB 免安装绿色运行）、更快冷启动（<0.5s）、零 Airspace 遮挡、更强 AI 运维工作台体验**，并从第一天起做好内核与 UI 的物理隔离，确保未来时机成熟时可低风险平行切换为 **纯 Rust + GPUI** 原生壳。

---

## 一、总体战略与架构铁律

### 1.1 双阶段演进路线

| 阶段 | 技术形态 | 定位与目标 | 预计周期 |
|---|---|---|---|
| **阶段一（当前落地）** | **Rust 核心 Workspace + Tauri 2（单 WebView2）+ React/TS** | 快速完成与现有 DeskHub 100% 功能齐平；利用 Windows 10/11 系统自带 WebView2 免打包浏览器内核，实现绿色轻量化与现代 AI 运维界面跃升 | **6–8 周**（含 P0 验证） |
| **阶段二（时机成熟时）** | **同一 Rust 核心 Workspace + `apps/deskhub-gpui` + `libghostty-vt`** | 平行新建原生 GPU 壳，共享同一份 `crates/*` 与 `deskhub.db`，逐功能补齐后无缝切换，冲刺 <80MB 内存与 120fps 纯原生形态 | 待触发（见 §7） |

> **关键认知（避免误区）**：
> - 无法在**同一个窗口内**把 Tauri 2 和 GPUI 混编（那会重新引入 WPF `WindowsFormsHost` 的 Airspace 遮挡噩梦）。
> - 真正的“慢慢变”是**双壳平行共存**：阶段一期间约 **65%–70%** 的高价值工程（存储/加密/RDP/SSH/SFTP/AI Agent/状态机）全部沉淀为纯 Rust Crate；阶段二只需重写约 **30%–35%** 的 UI 表现层。

### 1.2 从第一天起必须死守的 5 条架构铁律

1. **核心 Crate 零 `tauri` 依赖**：`crates/` 目录下任何项目的 `Cargo.toml` 严禁出现 `tauri`、`wry`、`tao` 依赖。协议与业务层完全不知道自己跑在 WebView 还是 GPUI 上。
2. **前端零业务逻辑**：TypeScript/React 里**只允许有纯 UI 展示态**（弹窗开关、表单临时输入、滚动位置、主题动画）。**严禁**在前端发 OpenAI 请求、写敏感命令正则、解析 `/proc` 监控、维护重连定时器或计算智能分组。
3. **统一 `Command / Event` + 原始数据 Sink 契约**：
   - 业务动作统一走 `runtime.dispatch(AppCommand)`，状态变化统一发 `AppEvent`（用 `ts-rs` 自动生成前端 TS 类型定义，消灭手写接口漂移）；
   - RDP 引擎只吐出标准 `RdpFrameEvent::DirtyRect { x, y, w, h, rgba }`；SSH 引擎只吐出原始字节流 `Bytes`；KRP 主控引擎（`deskhub-krp`）在阶段一经本地零拷贝 `frame_ws` 推流至单 WebView2 硬件解码，阶段二直接由 Rust 侧解码吐出标准帧给 GPUI `RenderImage`。阶段一由 `apps/deskhub-tauri` 桥接给 Canvas/`xterm.js`/WebCodecs，阶段二由 `apps/deskhub-gpui` 直传 GPU Texture/`libghostty-vt`。
4. **会话与多窗口状态常驻 Rust**：标签列表、分屏布局、拖出独立窗口的会话引用、重连调度与 AI 运行态全部归 `deskhub-runtime` 持有，UI 窗口只是状态投影。
5. **系统能力选用独立通用 Rust Crate**：托盘（`tray-icon`）、全局热键（`global-hotkey`）、原生菜单（`muda`）、文件选择框（`rfd`）、剪贴板（`arboard`）、Windows API（`windows`）均独立于 Tauri，阶段二直接原样沿用。

---

## 二、本机工具链现状与环境准备

已对当前 Windows 开发机实测探测，现状与补齐清单如下：

| 工具 | 当前状态 | 安装/配置要求 |
|---|---|---|
| `git` | ✅ 已安装 (`2.55.0`) | — |
| `node` / `npm` / `pnpm` | ✅ 已安装 (`Node 22.19` / `pnpm 11.7`) | 前端构建直接可用 |
| **Visual Studio Build Tools (MSVC)** | ❌ 未检测到完整工具链 | 安装 **VS 2022 Build Tools**，勾选「使用 C++ 的桌面开发」（MSVC v143 + Windows 10/11 SDK） |
| **Rust (`rustup` / `rustc` / `cargo`)** | ❌ 未安装 | 安装 `rustup-init.exe`，默认工具链选 `stable-x86_64-pc-windows-msvc` |
| **CMake + Ninja** | ❌ 未安装 | 随 VS Build Tools 勾选，或 `winget install Kitware.CMake Ninja-build.Ninja` |
| **vcpkg（构建 FreeRDP 3 关键）** | ❌ 未安装 | `git clone https://github.com/microsoft/vcpkg C:\vcpkg && C:\vcpkg\bootstrap-vcpkg.bat` |
| **LLVM / Clang（`bindgen` 需要）** | ❌ 未安装 | `winget install LLVM.LLVM`（供 Rust 生成 FreeRDP 3 C 头文件绑定） |

> **FreeRDP 3 依赖预构建建议**：优先使用 `vcpkg` manifest 模式（`vcpkg.json` 锁版本，triplet 用 `x64-windows-static-md` 或随包分发精简 DLL），并在 P0 阶段立刻跑通最小编译，避免中后期才踩链接坑。

---

## 三、目标工程结构与模块映射

### 3.1 Cargo Workspace 目录蓝图

```text
deskhub-rs/                         # 建议先在新目录或独立分支孵化，成熟后切换主线
├── Cargo.toml                      # Workspace 根配置 + 统一依赖版本
├── vcpkg.json                      # 锁定 freerdp3 / openssl / ffmpeg(可选) 版本
├── crates/
│   ├── deskhub-domain/             # 领域实体、枚举、ServerSettings、SmartGroup、规则校验
│   ├── deskhub-storage/            # SQLite WAL、Schema 迁移(v1..v4+)、仓储、AES-256-GCM+DPAPI、迁移包、审计日志
│   ├── deskhub-import-export/      # RDG(DPAPI解密) / CSV / JSON / .rdp 导出 / 偏好白名单导入导出
│   ├── deskhub-rdp/                # RdpBackend Trait + FreeRDP 3 封装 + 重连退避 + 断开原因码 + 快捷维护扫描码 + 截图
│   ├── deskhub-ssh/                # russh + russh-sftp + known_hosts + POSIX 资源监控 + 快捷命令 + 敏感命令拦截器
│   ├── deskhub-krp/                # 【新增】KuKu Remote (KRP) 纯主控薄封装：依赖 kuku-remote(去云端)，局域网直连+自建 kuku-relay+E2EE+剪贴板
│   ├── deskhub-ai/                 # OpenAI SSE 客户端 + Pi 架构 OpsAgent + 4+1 工具 + 80% 压缩 + Diff/回滚 + 会话持久化
│   ├── deskhub-win32/              # Windows 专属轻量封装：DPAPI、Per-Monitor V2 DPI/多屏几何、NamedPipe 单实例、协议深链
│   └── deskhub-runtime/            # 统一应用运行时：CatalogService、SessionManager(RDP/SSH/KRP)、布局/多窗状态、Command/Event 总线、端口探测
├── apps/
│   ├── deskhub-tauri/              # 【阶段一】Tauri 2 薄壳 + React 19 + TypeScript + Tailwind + shadcn/ui + xterm.js WebGL
│   │   ├── src-tauri/              # 仅做薄适配：Command 转发、RDP/KRP 二进制帧通道(含 kuku-remote frame_ws)、窗口/托盘/热键绑定
│   │   └── web/                    # React 前端（零业务逻辑；KRP 画布复用上游无业务音视频/键鼠工具模块）
│   └── deskhub-gpui/               # 【阶段二预留】纯 Rust GPUI 壳 + gpui-component + libghostty-vt
└── tests/
    └── fixtures/                   # 从现役 .NET 版导出的真实 deskhub.db（DPAPI/主密码/恢复密钥）黄金测试夹具
```

### 3.2 原 .NET 工程到新 Rust Workspace 映射表

| 原 .NET 项目 | 原代码量 | 目标 Rust Crate | 关键选型与变化 |
|---|---:|---|---|
| `DeskHub.Contracts` + `DeskHub.Domain` | ~816 行 | `deskhub-domain` | 纯 Rust struct/enum + `serde` + `uuid` + `chrono` |
| `DeskHub.Infrastructure` | ~2,412 行 | `deskhub-storage` + `deskhub-win32` | `rusqlite`(bundled) + `aes-gcm` + `pbkdf2` + `sha2` + `zeroize` + Win32 `CryptProtectData` |
| `DeskHub.Application` | ~1,614 行 | `deskhub-import-export` + `deskhub-runtime` | `quick-xml`(.rdg) + `csv` + `serde_json` |
| `DeskHub.Remote` + `DeskHub.Rdp` | ~1,959 行 | `deskhub-rdp` | 放弃 `mstscax.dll` COM，改用 **FreeRDP 3 (`libfreerdp3`)** 嵌入式库 + RGBA 脏矩形帧输出 |
| `DeskHub.Ssh`（非 UI 逻辑） | ~7,500 行 | `deskhub-ssh` + `deskhub-ai` | `russh` + `russh-sftp` + `reqwest`(SSE) + `similar`(Unified Diff) |
| **新增能力（KRP 远控主控）** | — | `deskhub-krp` | 原生引用 `reference-projects/kuku-remote/crate`（去云端），局域网直连 + 自建 `kuku-relay`，首期聚焦远程桌面四件套（见 §8） |
| `DeskHub.App` + `DeskHub.Ssh` UI | ~15,600 行 | `apps/deskhub-tauri`（未来 `deskhub-gpui`） | 整窗单 WebView2 + React + `xterm.js` WebGL + Canvas/WebGPU RDP 画布 + KRP WebCodecs 画布 |
| `DeskHub.Tests` | ~8,043 行 | 各 Crate `#[cfg(test)]` + `tests/` + Playwright | 完整移植全部防回归用例 + 新增跨语言数据库兼容夹具测试 |

---

## 四、数据与凭据 100% 兼容规范（老版平滑升级）

新版必须能够**直接打开并读写现役 .NET 版的 `data\deskhub.db`**，实现零成本无缝迁移。以下是经过源码逐行核验的字节级兼容契约：

### 4.1 目录与数据库路径（对应 `DatabaseLocator.cs`）
- 默认路径：程序根目录 `data\deskhub.db`（便携模式默认开启，继续兼容根目录 `deskhub.portable` 标记文件）；
- 日志目录：程序根目录 `logs\`（`session-YYYY-MM-DD.log`、`session-warnings.log`、`startup-YYYY-MM-DD.log`）；
- 截图目录：程序根目录 `screenshots\`；
- 结构升级前自动备份目录：`%LOCALAPPDATA%\DeskHub\data\backups\`；
- 连接参数：每次打开连接必须执行 `PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;`；建库/迁移时启用 `PRAGMA journal_mode=WAL;`。

### 4.2 Schema 兼容与 GUID 陷阱（⚠️ 极高危兼容细节！）

现役数据库已演进至 **Schema v4**（`SchemaVersions` 表记录版本 `1 / 3 / 4`，注意 v2 曾被 `feature/rustdesk-integration` 分支占用）：
- 核心表：`SchemaVersions`、`[Groups]`、`Servers`（含 v3 `OsType`）、`CredentialProfiles`（含 v4 `AuthType` / `KeyPath`）、`KeySlots`、`GatewayProfiles`、`AppSettings`、`UiState`、`Favorites`、`RecentConnections`、`SessionHistory`、`SmartGroups`、`AuditEvents`、`KnownHosts`（v3）。
- **KRP 协议扩展红线**：v1–v4 迁移内容永久冻结以保障老库零迁移成本兼容；新增的 KRP 连接协议字段、自建中继表与 KRP 主机指纹表一律从 **Schema v5（`Migration005`）** 起增量演进（详见 §8.3）。

> **🚨 关键字节级陷阱：`Microsoft.Data.Sqlite` 的 GUID 存储格式**
> - 原 .NET `Microsoft.Data.Sqlite` 写入 `Guid` 参数时，存的是 **大写带连字符文本**（例如 `550E8400-E29B-41D4-A716-446655440000`）；
> - Rust `uuid::Uuid::to_string()` 默认生成 **小写带连字符文本**！如果直接 `WHERE Id = ?` 查询老数据库，**将查不到任何行**！
> - **强制规范**：在 `deskhub-storage` 中封装 `DbUuid` 类型——**写入统一大写 `format!("{:X}", uuid.hyphenated())`**，读取解析大小写不敏感，条件查询兼容 `COLLATE NOCASE` 或统一大写化！

### 4.3 凭据加密与 DPAPI 字节级契约（对应 `CredentialVault.cs` & `AiSettingsStore.cs`）

| 加密项 | 算法与参数 | 固定常量 / AAD / Entropy（必须逐字节一致） |
|---|---|---|
| **主密码 KEK 派生** | `PBKDF2-HMAC-SHA256`，32 字节输出，默认 `600_000` 次迭代（读取 `KeySlots.KdfParamsJson` 中的 `iterations`） | `SlotType = "master"`，`KeySlotAad = "deskhub-keyslot\|v1"` |
| **DEK 包裹 / 密码加密** | `AES-256-GCM`：Key = 32B，Nonce = 12B，Tag = 16B（独立存于 `Tag` 列，Rust 解密时拼为 `ciphertext \|\| tag`） | 凭据密文 AAD = **`deskhub-credential\|v1\|{uuid_32位小写无连字符}`**（对应 C# `$"{profileId:N}"`，即 Rust `uuid.simple().to_string()`，**注意这里是小写无连字符！**） |
| **默认免密槽 (DPAPI)** | Win32 `CryptProtectData` / `CryptUnprotectData`（`dwFlags = 0`，当前用户作用域） | `SlotType = "dpapi"`，`OptionalEntropy` = UTF-8 字节 `"deskhub-dpapi-slot\|v1"` |
| **恢复密钥槽** | 32B 随机字节 → RFC 4648 无填充 Base32（52 字符按 7 字符分组，用 `-` 连接为 8 组） | `SlotType = "recovery"`，固定盐 `SHA256("deskhub-recovery-salt\|v1")`，AAD = `"deskhub-keyslot\|v1"` |
| **AI API Key** | 存于 `AppSettings["ai.key.enc"]`（Base64 编码的 DPAPI 密文） | `OptionalEntropy` = UTF-8 字节 `"DeskHub.AiSettings.v1"` |
| **RDG 导入解密** | Win32 `CryptUnprotectData`，`OptionalEntropy = None`，先试 `CurrentUser` 再试 `LocalMachine` | 解不开返回 `None` 如实提示，绝不崩溃 |

### 4.4 `AppSettings` 偏好白名单（对应 `PreferencesService.cs`）
原样保留 18 个白名单偏好键及其值域校验与**原子导入语义**（任意一条非法则整包拒绝，绝不应用半套偏好）：
`ui.themePreference`、`ui.showStatusBar`、`ui.layoutMode`、`ui.fullscreenTopBarMode`、`ui.barPosition`、`ui.barTriggerMode`、`ui.barPinned`、`ui.fullscreenQuickSwitch`、`ui.fullscreenMonitor`、`ui.batchConnectConcurrency`、`ui.autoReconnect.enabled`、`ui.autoReconnect.max`、`ui.autoReconnect.delays`、`ui.closeAction`、`ui.minimizeToTray`、`ui.aiSafetyMode`、`ai.contextWindow`、`credentials.defaultProfileId`。

---

## 五、历史踩坑红线总清单（32 条血泪教训——复刻严禁重犯！）

以下全部提取自本仓库真实提交历史与源码排障注释。**每一条在复刻实现时必须有对应防线和自动化测试用例覆盖。**

### A. 数据库、迁移与凭据安全（7 条红线）

| # | 历史踩坑（来源证据） | 真实根因 | 新架构硬规约与防回归要求 |
|---|---|---|---|
| **1** | **数据库迁移编号冲突导致启动即 `SQLite Error 1`**（`769c1cf` / `Migration003` / `Migration004`） | 分支迁移占用同版本号，或往已落库迁移里追加新列导致不再执行 | **迁移内容一经发布即永久冻结**；新增任何列/表一律开新版本号（从 `v5` 起）；所有 `ALTER TABLE` 必须先查 `PRAGMA table_info`，`CREATE TABLE` 必带 `IF NOT EXISTS`。 |
| **2** | **迁移器默认注册漏掉新迁移**（`SchemaMigrator.cs` L34） | 曾硬编码只注册 `Migration001`，测试库全部建出旧 schema 缺列 | 生产代码与测试辅助库**共用唯一常量 `ALL_MIGRATIONS`**，新增迁移必须在迁移单测中断言 `latest_version == ALL_MIGRATIONS.last().version`。 |
| **3** | **删除根级分组触发 SQLite 非空约束崩溃 & 孤儿分组隐身**（`e86fdb8` / `ServerCatalogService.cs` L151） | `Servers.GroupId` 非空外键；父分组缺失时树构建直接丢弃子节点 | 删根级组前必须在同一事务内将子服务器归入「未分组」物理组；构树时若某组 `ParentId` 指向不存在的组，降级挂到根层显示，绝不静默隐藏用户资产。 |
| **4** | **主密码启动锁竞态 & 取消解锁绕过认证**（`72d441f` / `f52aaf8`） | 解锁成功关对话框瞬间触发「最后窗口已关闭」退出；或点取消后未阻断连接导致以空凭据直连 | 主密码模式下**先完成解锁再创建/展示主窗口**；认证未通过直接以非零/取消态退出，且 `deskhub-runtime` 连接入口二次强校验 `vault.is_unlocked()`。 |
| **5** | **被服务器引用的凭据被误删**（`ICredentialProfileRepository.cs` L17） | 删除凭据未检查引用 | 删除前在事务中查询 `Servers` 与 `GatewayProfiles` 引用计数，有引用时返回明确拒绝错误；删除网关时则按设计将引用它的服务器安全置空回落直连。 |
| **6** | **敏感凭据误入日志或导出文件**（`SqliteAuditLog.cs` L9/69） | 调用方拼装日志/导出时意外带入密码、私钥或 API Key | 日志与审计模块内置**敏感键过滤兜底**；CSV/JSON/`.rdp`/偏好包导出严禁含任何密码字段；仅 `.deskhubbk` 迁移包带加密密文。 |
| **7** | **密码密文挪用 / 跨语言解密失败**（`CredentialVault.cs` L444） | `AesGcm` 参数序写反、AAD 与档案 ID 未绑定、或 GUID 大小写不一致 | 严格按 §4.3 契约实现；解密失败按“无密码”安全降级不崩溃；**必写黄金测试：直接用老 `.NET` 产出的 `deskhub.db` 验证 Rust 解密明文完全一致**；明文/DEK 一律使用 `zeroize` 擦除内存。 |

### B. RDP 引擎、重连与分辨率（7 条红线）

| # | 历史踩坑（来源证据） | 真实根因 | 新架构硬规约与防回归要求 |
|---|---|---|---|
| **8** | **RDP 会话累计 5GB 内存泄漏**（`a576b2c` / `ServerSettings.cs` L88 / `RdpSession.cs` L1016） | 位图持久化缓存无上限增长 + 宿主焦点引用链滞留未释放 | FreeRDP 3 默认关闭持久化位图缓存（保留配置开关但加内存上限）；会话结束严格 Drop FreeRDP 上下文、帧缓冲与通道资源，并编写“连断 20 次内存回落”压测。 |
| **9** | **重连/关闭卡死 UI 甚至进程残留文件锁**（`a9b118b` / `94ccb66` / `RdpSession.cs` L446） | 在 UI 线程同步销毁活动会话，或退出时后台连接阻塞进程数十秒导致 exe 被占用 | FreeRDP 3 整个连接事件循环、断开与资源释放**全部在独立 OS 线程执行**；UI 线程零同步阻塞；程序退出设明确宽限超时（如 1.5s）后兜底强制退出，绝不残留僵尸进程。 |
| **10** | **被顶号后两端自动重连死循环互踢**（`d052898` / `RdpSession.cs` L965） | 另一处登录导致断开（扩展原因码 `5`）后触发自动退避重连，双方互相踢下线 | 保留 `suppress_auto_reconnect(reason_code)` 规则：**原因码 5（被另一处连接取代）永不自动重连**，仅展示清晰状态并允许用户手动点「立即重连」。 |
| **11** | **连点重连引发句柄风暴 & 重连后画布空白**（`e4b75ae` / `RdpSession.cs` L509） | 未做防重入与冷却导致并发创建多个连接；重连时误摘除视图宿主导致新画面挂不上 | 保留 **600ms 重连冷却 + 单连接互斥锁 + `connection_generation` 代际递增号**（旧连接的异步事件和帧数据凡代际不符一律丢弃）；前端画布节点按 `sessionId` 稳定复用，不因重连销毁 DOM。 |
| **12** | **RDP 连接 1 秒即被服务器断开**（`12f4bb4` / `RdpSession.cs` L729） | 未默认开启 NLA / CredSSP 安全层协商 | FreeRDP 3 连接配置**默认开启 NLA (`NlaSecurity = true`) 与安全层协商**；完整移植 25 项扩展断开原因码中文映射与连接超时（45s）错误分类。 |
| **13** | **适应窗口/跨副屏分辨率错乱或 1:1 裁切**（`58eee06` / `76e55b3` / `d3a3f57`） | 未取真实物理像素（受主屏 DPI 虚拟化扭曲）、宽度为奇数、或缩放回退触发意外重连 | 通过 `deskhub-win32` 在 Per-Monitor V2 上下文实时查询窗口所在显示器物理像素；宽高强制夹紧 `200..8192` 且**宽度向下取偶数（`& ~1`）**；拖拽分格 **300ms 去抖**发 MS-RDPEDISP 更新；远端不支持动态改分辨率时优雅退回客户端缩放，**绝不自动重连**。 |
| **14** | **远程快捷维护 `Win+R` 命令截断 & 快捷键误触本地**（`58eee06` / `RdpMaintenance.cs` L40/57） | Windows 运行框 Edit 有 ~259 字符上限导致长 PowerShell 被静默截断；发 `Ctrl+Alt+Del` 会被安全层拦截 | 沿用短别名 + UTF-16LE Base64 编码将命令控制在 ~212 字符内；安全界面固定发送 `Ctrl+Alt+End` 扫描码（`0x1d, 0x38, 0xe04f`）；通过 FreeRDP 协议层直接注入键盘扫描码，彻底摆脱 `mstscax` `SendKeys` `E_FAIL`。 |

### C. SSH、SFTP、终端与资源监控（6 条红线）

| # | 历史踩坑（来源证据） | 真实根因 | 新架构硬规约与防回归要求 |
|---|---|---|---|
| **15** | **主机密钥校验被绕过风险**（`SshHostKeyGuard.cs` L11） | 无确认回调或弹窗关闭时误当成同意 | 首次连接必须弹窗展示 SHA-256 指纹供人工确认并落 `KnownHosts`；**指纹变更强制阻断告警**，不提供便捷关闭开关；关闭/取消弹窗一律视为拒绝。 |
| **16** | **终端输入无回显 & 敏感命令漏拦**（`10d17d0` / `SshSession.cs` L151/243） | 写入 SSH 通道未及时 Flush 被静默吞掉；多入口输入未收口 | `russh` 通道写入后确保立即发送；**键盘输入、粘贴、快捷命令、AI 回填全部统一收口至 `deskhub-ssh` 的行追踪拦截器**——未按回车前实时写远端回显，按下回车瞬间命中敏感规则即扣下回车弹二次确认，取消时补发 `Ctrl+C` 作废该行。 |
| **17** | **旧 WebView2 终端 3 大顽疾：内存膨胀、亮色滚动条/滞后、粘贴失效**（`11f3b51` / `216e4a8` / `3fa7af0`） | 过去每标签起独立 WebView2（+35MB/标签）、浏览器默认滚动条未隐藏、网页 `navigator.clipboard` 默认无权限静默失败 | ① 方案一强制**整窗共享单 WebView2**，严禁为每个终端开独立 WebView；② 终端容器 `overflow: hidden`，滚动完全由 `xterm.js` 接管，配合 `ResizeObserver` 去抖调用 `fitAddon.fit()` 并同步 SSH PTY 窗口尺寸；③ **复制/粘贴一律经 Tauri 原生剪贴板命令（`arboard`），绝不依赖网页剪贴板权限**。 |
| **18** | **SFTP 上传缺陷与断线重连卡死**（`a9b118b` / `SshSession.cs` L1521） | 同步锁冲突、大文件/中断未清理、旧 SSH/SFTP 连接在 UI 线程释放 | SFTP 通道与 Shell 通道复用连接但异步独立调度；上传/下载采用流式分块 + 取消令牌 + 真实进度回调 + 覆盖确认；断线重连先切代际号并在后台异步关闭旧连接。 |
| **19** | **资源监控脚本被远端 `PATH` 劫持或精简系统报错拖垮会话**（`SshResourceMonitor.cs` L63） | 远端自定义恶意/异常 PATH 或 BusyBox 无 `awk` | 独立 exec 通道执行监控脚本，首行显式重置安全 `PATH`；保留 BusyBox 无 `awk` 降级路径；任何解析或通道异常**静默停止监控，绝不影响终端与 SFTP 主会话**。 |
| **20** | **私钥认证与密码表单布局错乱**（`16b3e74` / `SshSession.cs` L1105） | 切换私钥模式后输入框重叠，口令短语处理不一致 | 私钥口令短语复用现有 `CredentialProfiles` 密码密文槽；前端凭据弹窗明确区分「密码 / 私钥」条件渲染区域，避免绝对定位挤压。 |

### D. Pi 架构 AI 运维 Agent（6 条红线）

| # | 历史踩坑（来源证据） | 真实根因 | 新架构硬规约与防回归要求 |
|---|---|---|---|
| **21** | **流式长回复被 HTTP 超时拦腰掐断**（`300889f` / `AiChatClient.cs` L38） | 给 HTTP 客户端设置了整体 `Timeout`，长诊断/长思考回复超过 60s 直接断流 | Rust `reqwest::Client` **禁止设置全局总超时**！非流式接口（模型列表/测试）使用单请求总超时 60s；流式 SSE 改用 **`tokio::time::timeout(60s, stream.next())` 空闲超时，收到任意 chunk 即自动续期**。 |
| **22** | **中止或崩溃留下残缺 `tool_calls` 致后续对话 400 报错**（`OpsAgentRuntime.cs` L105/548） | 历史里存在 `assistant.tool_calls` 但缺少成对 `role: "tool"` 结果 | 每次用户点击 Abort 中止时，强制为所有挂起的 `tool_call_id` 补齐「已由用户中止」的 `tool_result`；会话持久化采用**临时文件 + 原子 rename**；从磁盘恢复时自动检测并修复残缺工具链并立即回写健康快照。 |
| **23** | **审批等待期远端文件漂移导致静默覆盖 & 模糊替换误改**（`OpsTools.cs` L418 / `RemoteEditDiff.cs` L21） | 用户看 Diff 犹豫几分钟期间别人改了服务器配置，点批准后旧版本直接覆盖 | `remote_edit` / `remote_write` 在 Prepare 阶段记录远端文件校验和，**真正写入前二次拉取比对，发生漂移立即拒绝覆盖并提示重试**；`remote_edit` 匹配 0 处或 >1 处时明确报错，绝不静默误改。 |
| **24** | **AI 提示注入、凭据泄露与全盘搜索卡死**（`OpsTools.cs` L591 / `Linux远程集成方案.md` §4） | 远端日志含恶意指令或密码；`grep -r /` 扫全盘拖死服务器 | 保持三层安全防线：① 外发终端上下文与工具输出先过脱敏器；② 远端输出明确作为不可信数据包裹；③ `remote_search` 内置结果行数、文件大小与深度硬上限，且 AI 全程隔离 SSH 凭据与明文 API Key。 |
| **25** | **各家 OpenAI 兼容服务商行为差异**（`AiChatClient.cs` L32/103） | DeepSeek / Ollama / one-api / 代理对 `tools`、`reasoning_effort`、上下文超限报错格式不统一 | 完整移植能力探测与自动降级：识别 `tools` 不支持自动切换 ` ```run ` 文本模式；识别上下文超限自动触发 **80% 滑动投影 + 结构化摘要压缩**后重试；`reasoning_effort` 仅非空时写入请求体。 |
| **26** | **AI 面板流式映射泄漏与气泡裁切溢出**（`300889f` / `20fa6c3` / `8fbc33f` / `MarkdownRenderer.cs` L198） | 历史裁剪时未清流式行字典；横向容器无限宽导致长列表项被截断 | 裁剪对话渲染项时同步清理状态表；前端 Markdown 渲染器强制 `min-w-0 break-words`、代码块横向滚动、工具执行卡完成后默认折叠并支持一键展开查看详情与 Diff/回滚。 |

### E. 桌面交互、布局与窗口生命周期（6 条红线）

| # | 历史踩坑（来源证据） | 真实根因 | 新架构硬规约与防回归要求 |
|---|---|---|---|
| **27** | **关闭窗口重入崩溃 & 同步等异步导致假死**（`b358530` / `MainWindow.xaml.cs` L154/171/182） | `OnClosing` 里阻塞等异步读配置，或弹窗期间再次调用 `Close()` 引发嵌套异常 | Tauri `CloseRequested` 钩子内先 `prevent_close()`，改为纯异步状态机（带 `is_closing` 原子防重入锁）读配置/弹确认框，确认后再执行真实关闭。 |
| **28** | **沉浸全屏 5 连坑：左白条/右灰条、退出不还原最大化、最小化残留悬浮栏、竖排不生效、未高亮当前标签**（`e8a6fe4` / `eb5446e` / `8e44d53` / `5b21a6d` / `1b63a48` / `bfd02e6`） | 全屏切换漏重置边距/边栏宽度；未记录全屏前窗口态；独立悬浮窗未联动窗口最小化事件 | **彻底享受单 WebView 红利**：沉浸全屏悬浮栏、微缩边缘把手、键盘快切 HUD（`Ctrl+Alt+←/→/K/1-9`）全部在**主窗口内部 DOM 顶层覆盖渲染**（无 Airspace 遮挡、最小化自动随主窗口隐藏、零残留！）；进全屏前持久化原始最大化状态与窗口坐标，退出严格 1:1 还原；全屏模式下 CSS 显式归零所有侧栏与边距；悬浮栏原生用 Flex 实现 `top / left / right` 布局与防误触延迟。 |
| **29** | **目录树右键编辑作用在旧选中机器上**（`7db3220` / `ServersPage.xaml.cs` L717） | 右键未更新选中项，命令读的是全局 `SelectedItem` | 右键菜单打开时显式捕获 `targetNodeId` 并透传给所有菜单动作，严禁隐式读取全局选中状态。 |
| **30** | **弹窗保存失败清空用户输入 & 批量添加后目录不刷新**（`a2f0d43` / `1cdde0c`） | 提交动作先关窗或重置状态再写库；批量操作漏发刷新事件 | 表单提交期间仅置 Loading，**后端返回成功后才关闭弹窗**；校验/入库失败停留在弹窗并标红错误，保留全部已填内容；所有写操作统一经 `deskhub-runtime` 广播 `CatalogChanged` 事件驱动目录树刷新。 |
| **31** | **最小化误进托盘 & 托盘退出链路不一致**（`0a5bc89` / `TrayIconService.cs`） | 最小化与关闭驻留逻辑混淆 | 明确分离：**点最小化 = 普通任务栏最小化（绝不进托盘）**；仅点关闭 `×` 按 `ui.closeAction`（`ask` / `tray` / `exit`）执行，询问框支持「记住我的选择」。 |
| **32** | **图标名写错导致运行时整页崩溃 & 按钮图标错位**（`ce68ebe` / `86d693d` / `de85295`） | XAML 字符串枚举/码点编译期不检查，运行才炸 | React 侧统一使用 TypeScript 强类型图标组件（`lucide-react` + 自绘 Tux 企鹅 SVG），任何拼写错误在 `tsc` 编译期直接拦截；严格保留 40px 窄边栏居中与自定义标题栏融合标签行布局。 |

---

## 六、分阶段实施计划与量化验收标准

### P0 阶段：工具链搭建 + 核心风险 Spike（3–5 天，决定 Go / No-Go）

**目标**：先打通全项目风险最高的「Rust + FreeRDP 3 → Tauri 2 高速画面推流 + 单 WebView 终端」闭环，用真机数据验收，**严禁跳过 P0 直接堆业务代码**。

1. 补齐本机 MSVC / Rust（**`1.89+`，Workspace 直接采用 Rust Edition 2024**，并提前对齐 `tokio 1.43` / `windows 0.62` / `serde` 主版本，以便后续原生引入 `kuku-remote` 避免双份依赖编译） / CMake / Ninja / vcpkg / LLVM 工具链，建立最小 Cargo Workspace + `vcpkg.json`；Tauri 2 窗口配置从 P0 起统一启用 `--autoplay-policy=no-user-gesture-required --disable-features=DCompPresenter --disable-direct-composition-video-overlays`（规避 Windows WebView2 MPO 双光标冻结与音频静音限制）。
2. `crates/deskhub-rdp` 最小原型：
   - 嵌入 `libfreerdp3`（NLA/CredSSP 连接一台真实 Windows 主机）；
   - 开启 `rdpGdi` + `MS-RDPEDISP`（动态改分辨率）+ `CLIPRDR`（剪贴板）；
   - 通过 `Update->EndPaint` 截取脏矩形（Dirty Rect RGBA）发给 `FrameSink` Trait。
3. **RDP 高速推流通道设计（关键防卡顿！）**：
   - **绝对禁止**用普通 JSON `invoke` + Base64 传图像帧！
   - 采用 Tauri 2 **`ipc::Channel<InvokeResponseBody::Raw>`（原始二进制帧）** 或本地 `127.0.0.1` 随机端口一次性 Token 鉴权的高速二进制 WebSocket，帧格式：`[4B session_id][2B x][2B y][2B w][2B h][RGBA 或极速无损/LZ4 块]`；
   - 前端用 Canvas2D `putImageData` / WebGL2 `texSubImage2D` 仅局部重绘脏矩形，按 60fps `requestAnimationFrame` 合批提交。
4. 同窗口内同时打开 **2 个 RDP 分格 + 2 个 `xterm.js` WebGL SSH 标签**进行实测。

**P0 验收硬指标（达标才进入 P1）**：
- [ ] Windows 10/11 下 1080p/2K 桌面操作（拖动窗口、滚动代码、播放普通动画）延迟感与 `mstsc` 接近，无明显撕裂或掉帧；
- [ ] 拖动分屏改变大小 300ms 去抖后远端分辨率准确动态跟随，剪贴板双向复制正常、中文输入法打字无乱码/丢字；
- [ ] 空载内存 **≤ 120MB**，2 RDP + 2 SSH 并发内存 **≤ 320MB**，冷启动到首屏可交互 **≤ 600ms**；
- [ ] 连续断开/重连 15 次，内存与 GDI/内核句柄平稳回落无持续上涨。

---

### P1 阶段：领域层、SQLite 兼容存储与凭据安全底座（1.5 周）

**交付范围**：`deskhub-domain` + `deskhub-storage` + `deskhub-import-export` + `deskhub-win32`

1. 完整迁移实体与规则：`Server`（含 `OsType`、`ServerSettings`、`ColorTag`；**同步在领域层将操作系统 `OsType` 与连接协议 `ConnectionProtocol (Rdp | Ssh | Krp)` 解耦**——老库按 `OsType` 自动映射默认协议 `Windows→Rdp / Linux→Ssh`，绝不写死 `bool is_linux`，为 P4.5 接入 KRP 预留零重构扩展位）、`ServerGroup`、`CredentialProfile`（含 `AuthType`/`KeyPath`）、`GatewayProfile`、`SmartGroup` 规则引擎、`KnownHost`。
2. 完整实现 `SchemaMigrator`（兼容 v1~v4，支持 `PRAGMA quick_check`、升级前自动备份、失败回滚、拒绝降级、严格遵守红线 #1/#2）。
3. 实现 `CredentialVault`（严格按 §4.3 字节级契约实现 AES-256-GCM + PBKDF2 600k + Win32 DPAPI + 恢复密钥 + 双模式无损切换）与 `AiSettingsStore`。
4. 实现所有数据互通模块：
   - `.rdg` 导入（含 Win32 DPAPI 密码矩阵降级）；
   - CSV / JSON 导入（重复预览：覆盖/合并/跳过）与脱敏导出；
   - 导出标准 `.rdp` 文件；
   - 偏好包白名单原子导入导出（18 项键）；
   - `.deskhubbk` 迁移包导出/导入 + `SqliteAuditLog`（敏感字段兜底过滤）。

**P1 验收标准**：
- [ ] **黄金夹具测试 100% 通过**：直接读取老 `.NET` 版生成的真实 `deskhub.db`（覆盖 DPAPI 免密模式、主密码模式、恢复密钥模式、AI API Key、分组/收藏/最近/智能分组），全部记录与解密密码逐字节一致；
- [ ] 完整移植原项目 `Database`、`Credentials`、`Catalog`、`Rdg`、`ServerIO`、`SmartGroups`、`M5/M6` 全部单元测试并通过 `cargo test`。

---

### P2 阶段：SSH/SFTP 引擎 + Pi 架构 AI 运维 Agent + Runtime（1.5 周）

**交付范围**：`deskhub-ssh` + `deskhub-ai` + `deskhub-runtime`

1. **`deskhub-ssh`**：
   - 基于 `russh` 实现密码/私钥（含口令短语）认证、PTY 分配与窗口大小变更、强制 `KnownHosts` 校验回调（红线 #15）；
   - 统一输入拦截器 + 15+ 条可配置敏感命令正则规则（红线 #16）；
   - 基于 `russh-sftp` 的完整文件操作（列目录/新建/重命名/删除/chmod/流式上传下载带进度与取消/目录跟随 OSC 7）；
   - 移植无 Agent POSIX 资源采集脚本（独立 exec 通道、重置 PATH、2s/帧、BusyBox 降级，红线 #19）；
   - 每服务器 + 全局两级快捷命令与历史记录。
2. **`deskhub-ai`**：
   - `AiChatClient`：OpenAI Chat Completions 兼容协议、流式 SSE 空闲超时 60s（红线 #21）、模型拉取、连接测试、`reasoning_effort` 可选透传；
   - `OpsAgentRuntime`：完整移植 Pi 架构（`ssh_exec` / `remote_read` / `remote_edit` / `remote_write` / `remote_search` 4+1 工具、只读并行/变更串行、三种安全模式 `readonly / copilot / autonomous`、Abort 补齐残缺 `tool_calls`、运行中 Steer 插话、80% 滑动投影+自动摘要压缩、原子持久化与启动自愈、写前漂移校验与一键回滚、`OpsSkills` 自定义技能加载、全链路双向脱敏与审计）。
3. **`deskhub-runtime`**：
   - 统一 `Command / Event` 总线（`ts-rs` 导出 TS 契约）；
   - `SessionManager`（统一抽象 RDP/SSH 会话生命周期、批量连接并发 1–20、异步 TCP 端口在线探测 1.5s 超时/30s 缓存、凭据继承链解析与来源标注）；
   - `SingleInstanceGuard`（Windows NamedPipe 命令转发）与命令行/协议深链解析（`--connect`、`--goto`、`deskhub://`）。

**P2 验收标准**：
- [ ] `deskhub-ssh` 与 `deskhub-ai` **零 UI 依赖即可独立跑通完整单元测试**（覆盖流式超时续期、Abort 补全 tool_calls、80% 压缩、写前漂移检测、敏感命令拦截、主机密钥变更阻断）。

---

### P3 阶段：Tauri 2 桌面壳 + 完整 Linux SSH 工作台（1.5 周）

**交付范围**：`apps/deskhub-tauri`（桌面壳 + 资产管理 + SSH/SFTP/AI 全部 UI）

1. **桌面壳与主布局**：
   - 40px 窄边栏 + 自定义无边框标题栏融合标签行（标签状态点、色标、拖拽排序、中键关闭、右键批量菜单、拖拽出窗口拆分为独立会话窗口）；
   - 目录树浮层（搜索、快速连接 IP/IP:Port、多级分组、收藏/最近/智能分组、在线探测绿/红点与悬停延迟/上次连接信息、右键菜单严格绑定节点 ID 防红线 #29）；
   - `Ctrl+K` 快速跳转面板、会话总览卡片网格；
   - 四种布局切换（单标签 / 两列 / 两行 / 四宫格）+ 可拖拽分屏比例记忆 + 双击恢复等分；
   - 系统托盘（最小化不进托盘，关闭按 `ask/tray/exit` 策略，红线 #27/#31）+ 主密码启动锁弹窗（红线 #4）；
   - 完整设置页、服务器编辑弹窗、批量添加、凭据管理、网关管理、智能分组管理、导入预览（所有表单严格守红线 #30）。
2. **Linux SSH 运维工作台（四区布局）**：
   - 左栏：资源监控实时折线图（CPU/内存/网络/磁盘 + 系统信息卡）+ 快捷命令区；
   - 中栏：单 WebView 内的 `xterm.js` WebGL 终端（右键/快捷键复制粘贴走原生剪贴板、OSC 7 跟随、字体/字号/背景色配置、连接/断线状态提示）；
   - 底栏：SFTP 远程文件面板 + 本地文件面板（拖拽上传下载、覆盖确认、进度条、右键交给 AI 审计配置文件）；
   - 右栏：ZCode 风格 AI 运维面板（圆角输入卡、安全模式切换、模型/上下文用量显示、流式 Markdown + 思考过程 + 可折叠工具执行卡 + Diff 审批卡 + 回滚 + 中断恢复 + 导出报告）。

**P3 验收标准**：
- [ ] Linux SSH 端到端日常运维闭环完整可用（vim/htop 全屏、中文 IME、大文件 SFTP 上传下载、AI 流式诊断+编辑审批+中止恢复均通过真机验证）；
- [ ] 复现并逐项核验红线 #15–#32 全部不复发。

---

### P4 阶段：完整 Windows RDP 工作台 + 沉浸全屏 + 打包发布（1.5–2 周）

**交付范围**：补齐 FreeRDP 3 全量特性与生产级发布链路

1. **RDP 完整能力补齐**：
   - 分辨率模式（适应窗口动态更新 / 固定分辨率 / 连接即全屏分辨率）+ 跨多显示器 DPI 实时感知（红线 #13）；
   - 画质体验预设与 `PerformanceFlags` 逐项开关、色深 8–32 位；
   - 设备重定向：剪贴板、本地驱动器、打印机、智能卡、音频三模式、麦克风采集、键盘模式、管理会话（`/admin`）；
   - RD Gateway（TSG）支持与删除网关回落直连；
   - 自动重连退避（默认 `5s/15s/60s × 3`，可暂停/恢复，原因码 5 禁自动重连，红线 #10）+ 意外断开提示音 + 25 项断开原因中文分类；
   - 会话截图 PNG（直接从 Rust 帧缓冲编码落 `screenshots\`，不再依赖 `PrintWindow`）；
   - 远程快捷维护（修复剪贴板 `rdpclip`、重启资源管理器 `explorer`、任务管理器、安全界面 `Ctrl+Alt+End`，红线 #14）。
2. **沉浸全屏与全局热键**：
   - 主窗口真占满目标显示器（含任务栏，支持指定目标显示器与多屏独立窗口全屏）；
   - 窗口内原生悬浮切换栏（`top / left / right` 位置、边缘微缩把手 / 热区模式、防误触延迟、钉住、标签拖拽排序、活动高亮）+ 键盘快切 HUD（`Ctrl+Alt+←/→/K/\`/1-9`），彻底根治红线 #28；
   - 全局热键（`global-hotkey` 注册 `F11` / `Ctrl+Alt+Shift+F` 等可自定义快捷键），确保 RDP 画布获焦点时仍稳定触发。
3. **启动恢复会话、命令行、单实例与打包**：
   - 支持启动恢复上次打开标签、命令行 `--connect` / `--goto` / `deskhub://`、二次启动命名管道转发激活主窗口；
   - Release 构建优化（`lto = "thin"`、`strip = true`），产出免 .NET 绿色便携包（含程序 + 精简 FreeRDP DLL，目标 **≤ 30MB**）与可选安装程序，搭建 GitHub Actions 自动构建与全量测试流水线。

**P4 发布总验收清单**：
- [ ] 在**未安装任何 .NET Runtime 的干净 Windows 10/11 虚拟机**中解压即跑；
- [ ] 直接拷入老版本真实 `data\deskhub.db`，启动后分组、服务器、凭据（含免密与主密码模式）、已知主机、AI 配置 100% 无损继承；
- [ ] 连续高强度混合使用（4 台 RDP + 4 台 SSH 四宫格/全屏/独立窗口/AI 长对话）4 小时无崩溃、无卡死、内存平稳；
- [ ] 全量 Rust 单测 + 跨语言数据兼容测试 + 前端 E2E 回归全部绿灯。

---

### P4.5 阶段：KuKu Remote（KRP）纯主控集成（2–4 天，与 P4 收尾衔接）

> 完整设计边界、数据模型与模块复用清单见 **§8、KuKu Remote（KRP）主控集成专项设计**。

**交付范围**：`crates/deskhub-krp` + `Migration005`（Schema v5）+ `apps/deskhub-tauri/web` 极简 `KrpStageCanvas`

1. **后端原生接通（零修改上游 `kuku-remote/crate`）**：
   - 在 `crates/deskhub-krp` 中直接 path 依赖 `reference-projects/kuku-remote/crate`（`default-features = false`，彻底关闭 `cloud` 与 `piv`）；
   - 接入 `smart_connect_local_peer`（局域网 IP:Port 直连）、`scan_lan_peers`（局域网 UDP 17588 发现）、`smart_connect_self_hosted_peer` + `relay_bundle`（自建 `kuku-relay` 9 位设备码跨网直连/中继与 `kuku-relay://v1|enc1/...` 分享码导入）；
   - 复用 `kuku_remote::frame_ws::spawn_frame_ws_server_on_handle` 向单 WebView2 推送零拷贝二进制音视频帧与接收键鼠输入；
   - 将 KRP 纳入 `deskhub-runtime` 的统一 `SessionManager`（共享多标签、分屏、沉浸全屏、拖出独立窗口不断线热切槽位与重连状态机）。
2. **远程桌面四件套闭环**：
   - **视频**：单 WebView2 内 `KrpStageCanvas.tsx` 直接复用上游 `h264Decoder.ts` + `crispCanvas.ts` + `stageViewportEngine.ts`（WebCodecs 硬解 / Dual-YUV444 / 60–144Hz）；
   - **音频**：经 `frame_ws` 推送 `OP_AUDIO_FRAME` 给上游 `remoteAudioPlayer.ts`（支持标签级静音开关，多屏不重音）；
   - **键鼠**：经 `hidKeyMap.ts` 直走 `frame_ws` 二进制快路径，支持 CapsLock/NumLock 同步与防修饰键粘连；
   - **剪贴板**：由 Rust 侧 `arboard` 原生接管（不走浏览器剪贴板权限），与远端 `ClipboardBundle` 双向同步文本与 PNG 图片并防回环。
3. **凭据与安全收口**：
   - 静态连接密码统一存 DeskHub `CredentialVault`；5 分钟动态安全码通过 `AuthPending` 事件弹原生输入窗（不断连提交）；首次连接 Ed25519 主机指纹弹窗确认（复用 `SshHostKeyDialog` 交互规范）。

**P4.5 验收标准**：
- [ ] 在 DeskHub 标签页内分别通过「局域网 IP 直连」和「自建 `kuku-relay` + 9 位设备码」连接远端装有 KuKu 被控端的机器，四件套（60fps+ 视频、音频、键鼠、双向文本/图片剪贴板）工作正常；
- [ ] 与 RDP、SSH 混排在四宫格分屏、沉浸全屏及拖出独立窗口中均不断线、无 Airspace 遮挡、隐藏/关闭标签后 WebCodecs `VideoDecoder` 与内存平稳回收；
- [ ] 全程关闭云端编译特性（`cloud` feature 禁用），无任何外连官方 KuKu Cloud 请求，老 `.NET` 版 `deskhub.db` 升级至 v5 无损通过。

---

### P5 阶段（未来时机成熟时）：平行演进至 `apps/deskhub-gpui` 纯原生壳

**建议触发条件（满足其二再启动，避免过早优化）**：
1. 上游 `gpui` / `gpui-component` 在 Windows 下的 **中文拼音 IME（TSF/Imm32 候选框与快速上屏）已彻底稳定**；
2. 你对常驻内存（想从 ~120MB 压到 ~50MB）或 4K 120fps 多路高刷 RDP/终端渲染产生了真实刚需；
3. `crates/deskhub-*` 核心内核已稳定运行一段时间、需求趋于收敛。

**切换路径（零业务返工）**：
1. 在同一 Workspace 新增 `apps/deskhub-gpui`，直接依赖全部 `crates/deskhub-*`（含 `deskhub-krp`）与通用系统 crate（`tray-icon` / `global-hotkey` / `rfd` / `arboard`）；
2. RDP 画布直接将 `deskhub-rdp` 输出的 `DirtyRect` 写入 GPUI `RenderImage`（零 IPC 拷贝，彻底删除 Tauri 二进制帧桥接代码）；
3. KRP 画布在同一 `deskhub-krp` 上切换为 Rust 侧解码输出标准帧写入 GPUI `RenderImage`（初期复用上游 `src-lite/src/video_decoder.rs` 的 `openh264` 软解或补 Windows Media Foundation 硬解，音频走 `cpal`/WASAPI），协议/穿透/认证/自建中继/剪贴板零重写；
4. SSH 终端接入 `libghostty-vt` / `gpui-libghostty` 消费 `deskhub-ssh` 原始字节流；
5. 平行自用打磨至所有界面追平 `apps/deskhub-tauri`，随后切换发布入口、下线 Tauri 壳，用户 `deskhub.db` 无缝承接。

---

## 七、主要风险与应急预案

| 风险项 | 概率 | 影响 | 预案 |
|---|:---:|:---:|---|
| **FreeRDP 3 在 Windows MSVC 下编译/链接依赖繁琐** | 中 | 高 | P0 第一天优先用 `vcpkg` manifest 锁定构建；若 FFmpeg/H.264 静态链体积过大，先用 RemoteFX/GFX 基础解码跑通，后续按需开启硬件 H.264（Media Foundation）。 |
| **FreeRDP 3 个别企业环境特性（极老旧 Win2008 / 特殊智能卡/域策略）与微软 `mstscax` 有微小差异** | 低-中 | 中 | 因 `deskhub-rdp` 抽象了 `RdpBackend` Trait，极端情况下可保留「用系统 `mstsc.exe` 外部打开」快捷右键作为兜底逃生舱，不影响 99% 日常内嵌场景。 |
| **Tauri 2 多独立会话窗口内存略高于单窗口** | 中 | 低 | 仅在用户主动拖出标签时才按需创建新 `WebviewWindow`（共享同一 WebView2 进程组与 UserDataFolder），关闭独立窗口即销毁，主场景单窗口分屏零额外 WebView 开销。 |
| **开发过程中受诱惑把逻辑写进前端 TS** | 高 | 高（破坏 P5） | PR / 批次审查设硬检查项：`web/src/` 中严禁出现 `fetch` 直连 AI、正则表达式安全规则或业务状态机代码，一切逻辑必须进 `crates/`。 |
| **上游 `kuku-remote` 外部 git 依赖（`branch = "main"`）漂移或依赖树冲突** | 中 | 中 | `deskhub-rs` 通过 `Cargo.lock` 锁死 `kuku-core`/`kuku-proto`/`kuku-apk` 的具体 commit rev（或局部 vendor），并关闭 `cloud`/`piv` 特性且零修改上游源码，保持安全可控的单向升级。 |
| **单 WebView2 四宫格同时跑多路 KRP WebCodecs 硬解的显存/实例上限** | 低-中 | 中 | 严格沿用上游 `h264Decoder.ts` 的 2 帧低队列深度、用完即 `VideoFrame.close()` 与软解自动降级；隐藏标签或最小化窗口时自动暂停帧解码与渲染。 |

---

## 八、KuKu Remote（KRP）主控集成专项设计

> **参考源码**：已拉取至 [reference-projects/kuku-remote](./reference-projects/kuku-remote)（基线 `v0.1.9.012`，Rust Edition 2024）。  
> **定位**：与现有无 Agent 的 RDP/SSH 互补，作为 DeskHub 的第三连接协议（`KRP`），补齐**跨公网 NAT 穿透（自建中继）、macOS/Linux 图形桌面、Android 远控与高帧率音视频远程桌面**场景。

### 8.1 集成边界与前置红线
1. **使用与合规边界**：纯个人自用场景下使用 AGPL-3.0-only 的 `kuku-remote` 无对外分发开源与去品牌化负担（若未来改变定位对外分发，需再评估 AGPLv3 开源义务或解耦）。
2. **仅集成主控端（Controller）**：DeskHub 本身**不集成被控端**（不引入 Windows Session 0 服务、UAC 安全桌面桥接、`MttVDD` 虚拟显卡驱动、防窥黑屏和底层录屏），保持主控工具安全面干净、零管理员提权需求、低杀软误报；远端被控机统一安装独立的 `KuKu Remote` / `KuKu Remote Lite` 或无桌面 `kuku-remote-agent`。
3. **彻底去云端**：依赖 `kuku-remote` 时强制 `default-features = false`（关闭 `cloud` 与 `piv`），不依赖闭源官方 KuKu Cloud 账号与官方中继，仅保留 **局域网直连（UDP 17588 发现 + IP:Port / IPv6 / Tailscale P2P）+ 自建 [`kuku-relay`](https://github.com/kukuvm/kuku-relay)（含 9 位设备码跨网穿透与 16 通道条带中继）**。
4. **上游零侵入原则**：绝不直接魔改 `reference-projects/kuku-remote/crate` 内部源码（[frame_ws.rs](./reference-projects/kuku-remote/crate/src/frame_ws.rs#L167-L195) 已原生放行 `tauri://localhost` 与 `http://127.0.0.1:*`），所有 DeskHub 适配代码全部收口在 `crates/deskhub-krp` 薄封装层内。
5. **首期能力范围**：聚焦远程桌面核心四件套（**视频 + 音频 + 键鼠 + 剪贴板**）嵌入 DeskHub 标签页；文件传输、端口映射（`-L`/`-D`）、屏幕墙、免 SSH 持久终端与 MCP 网关均作为后续按需扩展项，不膨胀首期交付。

### 8.2 模块边界与依赖治理
- **Rust 侧（`crates/deskhub-krp`，零 `tauri` 依赖）直接消费的上游公开 API（[crate/src/lib.rs](./reference-projects/kuku-remote/crate/src/lib.rs#L80-L120)）**：
  - 建连与选路：`smart_connect_local_peer`、`smart_connect_self_hosted_peer_with_mode`、`connect_self_hosted_room`、`scan_lan_peers`；
  - 自建中继与分享码：`load_self_hosted_relays` / `save_self_hosted_relays`、`probe_self_hosted_node`、`relay_bundle`（`kuku-relay://v1/...` 与 PBKDF2+AES-GCM `kuku-relay://enc1/...` 编解码）；
  - 会话控制：`KrpRemoteClient`（画质/FPS/编码预设、多显示器列表与切换、分辨率适配、`ClipboardBundle` 读写、动态码 `set_auth_pending_notifier` / `submit_pending_auth`、Ed25519 TOFU 主机指纹校验与重连票据）；
  - 媒体与输入本地通道：`frame_ws::spawn_frame_ws_server_on_handle` + `FrameWsTicketStore`（仅暴露给 `apps/deskhub-tauri` 阶段一适配层挂载）。
- **状态与凭据隔离（Single Source of Truth）**：
  - 服务器列表、备注、分组、连接密码/PIN 与自建中继 Access Key **统一存于 DeskHub SQLite + `CredentialVault`**，连接时仅在内存传入 `deskhub-krp`；
  - KRP 协议专属持久化文件（`controller_ed25519.key`、`pinned_hosts.json`、`dynamic_net_profile.json`）统一隔离在便携目录 `data\kuku\` 下，不污染 `%APPDATA%` 也不与系统单独安装的官方 KuKu Remote 冲突。

### 8.3 数据模型与 `Migration005`（Schema v5）预案
在老 `.NET` 版 Schema v4 之后新增独立迁移 `Migration005`（严格遵循红线 #1/#2，所有 `ALTER TABLE` 先查 `PRAGMA table_info`、`CREATE TABLE` 带 `IF NOT EXISTS`）：
1. **`Servers` 表增量扩展**：
   - `Protocol INTEGER NOT NULL DEFAULT 0`（`0 = Auto(按 OsType 推演 Rdp/Ssh)`，`1 = Rdp`，`2 = Ssh`，`3 = Krp`，确保老库升级零破坏）；
   - KRP 专属配置存入现有版本化 `SettingsJson`（避免宽表爆炸）：连接模式（`lan_direct` / `self_hosted_relay` / `auto`）、9 位 `peer_id`、绑定的自建中继 `relay_id`、画质/帧率/是否开启声音/YUV444 偏好。
2. **新增 `SelfHostedRelays` 表**：存自建 `kuku-relay` 节点（`Id` 大写 `DbUuid`、`Name`、`WsUrl`、可选钉扎的 `ServerPubkeyHex`、`ConnectionMode`，Access Key 复用 `CredentialVault` 加密槽不落明文）。
3. **新增或复用主机指纹表**：KRP Ed25519 主机指纹可独立存 `KrpKnownHosts`（或在 `data\kuku\pinned_hosts.json` 与 DB 间单向同步），指纹变更时一律阻断并弹窗提示。

### 8.4 远程桌面四件套与交互闭环

| 模块 | 阶段一（Tauri 2 单 WebView2）实现方案 | 关键细节与防坑 |
|---|---|---|
| **视频画面** | `apps/deskhub-tauri/web` 新增轻量 `KrpStageCanvas.tsx`，复用上游 [h264Decoder.ts](./reference-projects/kuku-remote/src/utils/h264Decoder.ts) + [crispCanvas.ts](./reference-projects/kuku-remote/src/utils/crispCanvas.ts) + [stageViewportEngine.ts](./reference-projects/kuku-remote/src/utils/stageViewportEngine.ts) | 仅挂载单个满幅 `<canvas>` + 精简浮动条（画质/FPS/多显示器/静音/Ctrl+Alt+Del），绝不引入 `kuku-remote` 的侧边栏与外壳；强制 WebView2 防 MPO 启动参数；窗口切换/分屏复用稳定节点不重建 WebSocket；截图直接导出 `<canvas>` 或取最新解码帧落 `screenshots\` |
| **远程音频** | `frame_ws` 直接推送 `OP_AUDIO_FRAME`（20ms 立体声 IMA-ADPCM）给 [remoteAudioPlayer.ts](./reference-projects/kuku-remote/src/utils/remoteAudioPlayer.ts) | 3 秒静音自动挂起释放 WASAPI；支持每标签独立静音开关，多窗口/分屏复用上游音频归属仲裁避免重音 |
| **键鼠输入** | `KrpStageCanvas.tsx` 用 [hidKeyMap.ts](./reference-projects/kuku-remote/src/utils/hidKeyMap.ts) 将指针、滚轮与键盘转为 `KrpInputPacket` 经 `frame_ws` 二进制直发 Rust | 绕过 Tauri JSON IPC 序列化延迟；保留 DeskHub 全局热键（`F11` 全屏不变）；如后续需在全屏内完全透传 `Win`/`Alt+Tab`，可按需参考上游 [system_key_hook.rs](./reference-projects/kuku-remote/src-tauri/src/system_key_hook.rs) 补齐低级键盘钩子 |
| **双向剪贴板** | **Rust 侧通过 `arboard` 原生监听与读写**，与 `KrpRemoteClient` 的 `ClipboardBundle`（文本 + PNG 图片）双向同步 | 完全绕开浏览器剪贴板权限坑（与红线 #17 一致）；采用内容哈希（FNV-1a/SHA-256）+ 来源标记防止本地↔远端回环刷写 |
| **认证与多窗** | 永久密码自动从 `CredentialVault` 注入；5 分钟动态安全码通过 `AuthPending` 事件弹 DeskHub 原生输入窗（调用 `submit_pending_auth` 不断连提交）；首次连入/指纹变更弹 Ed25519 确认窗 | 拖出标签拆为独立 `WebviewWindow` 时，因 `KrpRemoteClient` 常驻 `deskhub-runtime`，仅需签发新 `frame_ws` 票据迁移槽位即可**零断线热迁移** |

### 8.5 阶段二（GPUI）零返工演进路径
未来启动 P5（`apps/deskhub-gpui`）时：
- `crates/deskhub-krp` 的建连、局域网发现、自建中继、P2P 打洞、E2EE、认证、重连状态机与 `arboard` 剪贴板 **100% 原样复用**；
- 仅在 `deskhub-krp` 增加原生视频帧输出适配器（初期可直接借鉴 [src-lite/src/video_decoder.rs](./reference-projects/kuku-remote/src-lite/src/video_decoder.rs) 的 `openh264` 解码管线，高刷需求再补 Windows Media Foundation D3D11 硬解）将帧写入 GPUI `RenderImage`，并用 `cpal`/WASAPI 播放 IMA-ADPCM 音频，平滑下线 Tauri `frame_ws` 桥接。

### 8.6 可供 P3/P4 直接参考的上游 Tauri 2 Windows 实战代码
除作为 KRP 协议依赖外，`reference-projects/kuku-remote` 在 Tauri 2 + Windows 桌面工程上的多处踩坑实现可直接作为 DeskHub P3/P4 的参考蓝本：
- 系统快捷键拦截（`WH_KEYBOARD_LL` + `RIDEV_NOHOTKEYS` + 防杀软屏蔽看门狗）：[system_key_hook.rs](./reference-projects/kuku-remote/src-tauri/src/system_key_hook.rs)
- 原生光标锁定与 UAC/失焦强制释放：[pointer_lock.rs](./reference-projects/kuku-remote/src-tauri/src/pointer_lock.rs)
- WebView2 环境变量/目录隔离与瞬态初始化 4 步重试恢复：[src-tauri/src/lib.rs](./reference-projects/kuku-remote/src-tauri/src/lib.rs)
- 系统托盘与无死锁异步浮窗构建：[desktop_tray.rs](./reference-projects/kuku-remote/src-tauri/src/desktop_tray.rs)
- Chrome 式跨窗口拖拽拆出与合并标签计算：[stageTabDrag.ts](./reference-projects/kuku-remote/src/utils/stageTabDrag.ts)
