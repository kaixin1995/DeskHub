/**
 * 仅用于 `vite dev` 浏览器预览与自动化 UI/布局/性能验证的 Tauri v2 IPC 模拟桥。
 * 通过 `import.meta.env.DEV` 严格隔离，生产构建 (`vite build`) 会将其 100% Tree-Shake 移除。
 */

import type {
  AppEvent,
  CatalogSnapshot,
  KrpDiscoveredPeer,
  RuntimeInfo,
  SftpDirListing,
} from "../types";

type CallbackFn = (payload: unknown) => void;

const callbacks = new Map<number, CallbackFn>();
const eventListeners = new Map<string, Set<number>>();
let nextCbId = 1;
let rdpChannelCbId: number | null = null;
let rdpChannelSeq = 0;

function emitEvent(event: string, payload: unknown) {
  const set = eventListeners.get(event);
  if (!set) return;
  for (const id of Array.from(set)) {
    const fn = callbacks.get(id);
    if (fn) {
      fn({ event, id, payload });
    }
  }
}

function emitAppEvent(ev: AppEvent) {
  emitEvent("deskhub://event", ev);
}

function uuidToBytes(uuid: string): Uint8Array {
  const hex = uuid.replace(/-/g, "");
  const out = new Uint8Array(16);
  for (let i = 0; i < 16; i++) {
    out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16) || 0;
  }
  return out;
}

/** 构造与后端 `deskhub-rdp` 完全一致的二进制脏矩形帧（36B 头 + RGBA 像素） */
function pushSyntheticRdpFrame(sessionId: string, w: number, h: number, tick: number) {
  if (rdpChannelCbId === null) return;
  const cb = callbacks.get(rdpChannelCbId);
  if (!cb) return;
  const rgbaLen = w * h * 4;
  const buf = new ArrayBuffer(36 + rgbaLen);
  const u8 = new Uint8Array(buf);
  const dv = new DataView(buf);
  u8.set(uuidToBytes(sessionId), 0);
  dv.setUint32(16, 0, true);
  dv.setUint32(20, 0, true);
  dv.setUint32(24, w, true);
  dv.setUint32(28, h, true);
  dv.setUint32(32, rgbaLen, true);

  // 绘制高对比度深蓝 Windows 风格桌面 + 窗口卡片 + 底部任务栏
  for (let y = 0; y < h; y++) {
    const isTaskbar = y >= h - 44;
    const isWinCard = xInRange(w, y);
    for (let x = 0; x < w; x++) {
      const off = 36 + (y * w + x) * 4;
      if (isTaskbar) {
        u8[off] = 18;
        u8[off + 1] = 28;
        u8[off + 2] = 44;
        u8[off + 3] = 255;
      } else if (isWinCard && x >= 110 && x <= w - 110) {
        const isTitle = y < 128;
        u8[off] = isTitle ? 32 : 24;
        u8[off + 1] = isTitle ? 66 : 36;
        u8[off + 2] = isTitle ? 118 : 54;
        u8[off + 3] = 255;
      } else {
        const gx = Math.floor((x / w) * 40);
        const gy = Math.floor((y / h) * 56);
        u8[off] = 16 + gx;
        u8[off + 1] = 42 + gy;
        u8[off + 2] = 96 + ((gx + gy + tick * 6) % 45);
        u8[off + 3] = 255;
      }
    }
  }
  cb({ index: rdpChannelSeq++, message: buf });
}

function xInRange(_w: number, y: number): boolean {
  return y >= 90 && y <= 460;
}

const nowIso = "2026-12-17T11:30:00Z";
const G_PROD = "11111111-1111-4111-8111-111111111111";
const G_LINUX = "22222222-2222-4222-8222-222222222222";
const G_KUKU = "33333333-3333-4333-8333-333333333333";

const S_WIN1 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const S_WIN2 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const S_LIN1 = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1";
const S_KRP1 = "cccccccc-cccc-4ccc-8ccc-ccccccccccc1";

const C_ADMIN = "dddddddd-dddd-4ddd-8ddd-ddddddddddd1";
const C_OPS = "dddddddd-dddd-4ddd-8ddd-ddddddddddd2";
const R_HOME = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee1";
const SG_LINUX = "ffffffff-ffff-4fff-8fff-fffffffffff1";

const state: {
  runtimeInfo: RuntimeInfo;
  catalog: CatalogSnapshot;
  appSettings: Record<string, string>;
  uiState: Record<string, string>;
  aiSettings: {
    baseUrl: string;
    apiKey: string;
    model: string;
    reasoning: string;
    contextWindowTokens: number;
  };
  quickCommands: Array<{
    id: string;
    serverId: string | null;
    name: string;
    command: string;
    autoEnter: boolean;
    category: string;
  }>;
  audits: Array<{
    id: string;
    at: string;
    action: string;
    targetId: string | null;
    result: string;
  }>;
} = {
  runtimeInfo: {
    appVersion: "2.0.0",
    rdpEngineName: "FreeRDP 3.x Native (Win64)",
    rdpIsRealEngine: true,
    krpCloudDisabled: true,
    schemaVersion: 5,
    databasePath: "D:\\DeskHub\\data\\deskhub.db",
    vaultStatus: "Unlocked" as const,
    isDpapiMode: true,
    isDpapiUnreadable: false,
    monitors: [
      {
        bounds: { left: 0, top: 0, right: 2560, bottom: 1440 },
        workingArea: { left: 0, top: 0, right: 2560, bottom: 1400 },
        dpiScaleX: 1.25,
        dpiScaleY: 1.25,
      },
      {
        bounds: { left: 2560, top: 0, right: 4480, bottom: 1080 },
        workingArea: { left: 2560, top: 0, right: 4480, bottom: 1040 },
        dpiScaleX: 1.0,
        dpiScaleY: 1.0,
      },
    ],
  },

  catalog: {
    groups: [
      { id: G_PROD, parentId: null, name: "生产 Windows 集群", sortOrder: 0, createdAt: nowIso, updatedAt: nowIso },
      { id: G_LINUX, parentId: null, name: "核心 Linux 节点", sortOrder: 1, createdAt: nowIso, updatedAt: nowIso },
      { id: G_KUKU, parentId: null, name: "KuKu 局域网/中继", sortOrder: 2, createdAt: nowIso, updatedAt: nowIso },
    ],
    servers: [
      {
        id: S_WIN1,
        groupId: G_PROD,
        name: "WIN-ERP-01",
        host: "192.0.2.11",
        port: 3389,
        osType: "Windows",
        protocol: "Rdp",
        notes: "核心 ERP 应用主机",
        tagsJson: '["prod","erp"]',
        credentialProfileId: C_ADMIN,
        gatewayProfileId: null,
        settingsJson: '{"colorTag":"blue"}',
        sortOrder: 0,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
      {
        id: S_WIN2,
        groupId: G_PROD,
        name: "WIN-DB-02",
        host: "192.0.2.12",
        port: 3389,
        osType: "Windows",
        protocol: "Rdp",
        notes: "SQL Server 备库",
        tagsJson: '["prod","db"]',
        credentialProfileId: C_ADMIN,
        gatewayProfileId: null,
        settingsJson: '{"colorTag":"orange"}',
        sortOrder: 1,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
      {
        id: S_LIN1,
        groupId: G_LINUX,
        name: "PROD-NGINX-01",
        host: "198.51.100.21",
        port: 22,
        osType: "Linux",
        protocol: "Ssh",
        notes: "边缘反向代理集群主节点",
        tagsJson: '["prod","nginx","linux"]',
        credentialProfileId: C_OPS,
        gatewayProfileId: null,
        settingsJson: '{"colorTag":"green"}',
        sortOrder: 0,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
      {
        id: S_KRP1,
        groupId: G_KUKU,
        name: "STUDIO-GPU-WORKSTATION",
        host: "203.0.113.88",
        port: 17582,
        osType: "Windows",
        protocol: "Krp",
        notes: "4K 60fps 内网图形工作站",
        tagsJson: '["gpu","kuku"]',
        credentialProfileId: null,
        gatewayProfileId: null,
        settingsJson: '{"colorTag":"purple"}',
        sortOrder: 0,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
    ],
    credentials: [
      {
        id: C_ADMIN,
        name: "域管理员默认账号",
        username: "Administrator",
        domain: "CORP",
        authType: "Password",
        keyPath: null,
        hasPassword: true,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
      {
        id: C_OPS,
        name: "Linux 运维私钥",
        username: "ops",
        domain: null,
        authType: "PrivateKey",
        keyPath: "~/.ssh/id_ed25519",
        hasPassword: false,
        createdAt: nowIso,
        updatedAt: nowIso,
      },
    ],
    gateways: [
      {
        id: "77777777-7777-4777-8777-777777777771",
        name: "总部 DMZ RD Gateway",
        hostname: "rdgw.corp.local",
        port: 443,
        credentialProfileId: C_ADMIN,
      },
    ],
    relays: [
      {
        id: R_HOME,
        name: "自建上海中继节点",
        wsUrl: "wss://relay.internal.local:17582/ws",
        serverPubkeyHex: "ab12cd34ef567890ab12cd34ef567890ab12cd34ef567890ab12cd34ef567890",
        connectionMode: "auto",
        hasAccessKey: true,
      },
    ],
    smartGroups: [
      {
        id: SG_LINUX,
        name: "全部 Linux 生产机",
        ruleJson: '{"osType":"Linux","tag":"prod"}',
        sortOrder: 0,
      },
    ],
    favorites: [S_WIN1, S_LIN1],
    recents: [
      { serverId: S_LIN1, lastConnectedAt: nowIso, resultCode: 0, connectionCount: 18 },
      { serverId: S_WIN1, lastConnectedAt: nowIso, resultCode: 0, connectionCount: 12 },
    ],
    knownHosts: [
      {
        host: "198.51.100.21",
        port: 22,
        fingerprint: "SHA256:9xK2vR8pL0mN4qT7wY1zB5cD6eF3gH8jK2lM9nP0qRs",
        keyTypeName: "ssh-ed25519",
        firstTrustedAt: nowIso,
      },
    ],
    krpKnownHosts: [],
    smartGroupMatches: { [SG_LINUX]: [S_LIN1] },
    vaultStatus: "Unlocked",
  },

  appSettings: {
    "ui.themePreference": "dark",
    "ui.closeAction": "ask",
    "ui.autoReconnect.enabled": "1",
    "ui.autoReconnect.delays": "5000,15000,60000",
    "ui.autoReconnect.max": "3",
    "ui.soundOnDisconnect": "1",
    "ui.aiSafetyMode": "copilot",
    "ui.batchConnectConcurrency": "5",
    "ui.barPosition": "top",
    "ui.barTriggerMode": "handle",
    "ui.fullscreenMonitor": "auto",
    "ui.showStatusBar": "always",
    "ui.restoreTabsOnStart": "0",
    "credentials.defaultProfileId": C_ADMIN,
  } as Record<string, string>,

  uiState: {} as Record<string, string>,
  aiSettings: {
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-demo-masked",
    model: "deepseek-chat",
    reasoning: "",
    contextWindowTokens: 128000,
  },
  quickCommands: [
    { id: "qc-1", serverId: null, name: "查看 Nginx 状态", command: "systemctl status nginx --no-pager", autoEnter: true, category: "内置" },
    { id: "qc-2", serverId: null, name: "磁盘空间概览", command: "df -hT", autoEnter: true, category: "内置" },
    { id: "qc-3", serverId: null, name: "监听端口", command: "ss -tulnp", autoEnter: true, category: "内置" },
  ],
  audits: [
    { id: "a1", at: nowIso, action: "server.connect", targetId: S_LIN1, result: "ok" },
    { id: "a2", at: nowIso, action: "vault.unlock", targetId: null, result: "ok" },
    { id: "a3", at: nowIso, action: "danger.blocked", targetId: "rm -rf /var/log/*", result: "blocked" },
  ],
};

const BUILTIN_DANGER = [
  { id: "builtin-0", name: "递归强制删除", pattern: "(?i)\\brm\\s+(-[a-z]*r[a-z]*f)", description: "递归强制删除文件或目录，误删不可恢复。", critical: true, enabled: true },
  { id: "builtin-1", name: "格式化文件系统", pattern: "(?i)\\b(mkfs|wipefs|fdisk)\\b", description: "格式化或修改磁盘分区——目标分区全部数据可能丢失。", critical: true, enabled: true },
  { id: "builtin-2", name: "停止 SSH 远程服务", pattern: "(?i)\\b(systemctl|service)\\s+stop\\s+sshd?\\b", description: "关闭 SSH 服务将导致远程管理连接永久中断。", critical: true, enabled: true },
  { id: "builtin-3", name: "数据库删库/清空", pattern: "(?i)\\b(drop\\s+database|truncate\\s+table)\\b", description: "将永久删除数据库或数据表内容。", critical: true, enabled: true },
];

const activeTimers = new Map<string, number>();

function startMockRdpLoop(sessionId: string, w: number, h: number) {
  let tick = 0;
  setTimeout(() => {
    emitAppEvent({
      type: "sessionStateChanged",
      sessionId,
      protocol: "rdp",
      state: "Connected",
      disconnectReason: 0,
    });
    pushSyntheticRdpFrame(sessionId, w, h, tick++);
  }, 120);
  const timer = window.setInterval(() => {
    pushSyntheticRdpFrame(sessionId, w, h, tick++);
  }, 1200);
  activeTimers.set(sessionId, timer);
}

function startMockSshLoop(sessionId: string, title: string) {
  setTimeout(() => {
    emitAppEvent({
      type: "sessionStateChanged",
      sessionId,
      protocol: "ssh",
      state: "Connected",
      disconnectReason: 0,
    });
    emitAppEvent({
      type: "sshHostInfo",
      sessionId,
      info: {
        hostname: title.toLowerCase(),
        osName: "Ubuntu 24.04.2 LTS",
        kernel: "6.8.0-51-generic",
        arch: "x86_64",
        cpuCores: 8,
        uptimeText: "up 42 days, 6:18",
      },
    });
    emitAppEvent({
      type: "sshCwdChanged",
      sessionId,
      cwd: "/etc/nginx",
    });
    emitAppEvent({
      type: "sshOutput",
      sessionId,
      dataUtf8Lossy:
        "\x1b[32mWelcome to Ubuntu 24.04.2 LTS (GNU/Linux 6.8.0-51-generic x86_64)\x1b[0m\r\n" +
        "DeskHub Pure-Rust SSH (russh + xterm.js WebGL) · 中文 UTF-8 跨包解码正常\r\n" +
        "\x1b[36mops@prod-nginx-01\x1b[0m:\x1b[34m/etc/nginx\x1b[0m$ ",
    });

    // 预填充 8 帧平滑监控波形
    for (let i = 0; i < 8; i++) {
      emitAppEvent({
        type: "sshResourceFrame",
        sessionId,
        frame: {
          cpuPercent: 18 + ((i * 7) % 24),
          memUsedMb: 5120 + i * 64,
          memTotalMb: 16384,
          memPercent: 31.2 + i * 0.4,
          diskUsedGb: 48.2,
          diskTotalGb: 200,
          diskPercent: 24.1,
          netRxBytesPerSec: 128000 + i * 19500,
          netTxBytesPerSec: 64000 + i * 9100,
          load1m: 0.42 + i * 0.05,
        },
      });
    }
  }, 120);
}

async function handleInvoke(cmd: string, args: Record<string, unknown> = {}): Promise<unknown> {
  // Tauri internal event plugin & window API
  if (cmd === "plugin:event|listen") {
    const ev = String(args.event ?? "");
    const handlerId = Number(args.handler);
    if (!eventListeners.has(ev)) eventListeners.set(ev, new Set());
    eventListeners.get(ev)!.add(handlerId);
    return handlerId;
  }
  if (cmd === "plugin:event|unlisten") {
    const ev = String(args.event ?? "");
    const id = Number(args.eventId);
    eventListeners.get(ev)?.delete(id);
    return null;
  }
  if (cmd.startsWith("plugin:window|")) {
    if (cmd.endsWith("is_maximized")) return false;
    return null;
  }

  switch (cmd) {
    case "get_runtime_info":
      return state.runtimeInfo;
    case "get_catalog_snapshot":
      return { ...state.catalog };
    case "get_all_app_settings":
      return { ...state.appSettings };
    case "set_app_setting": {
      state.appSettings[String(args.key)] = String(args.value ?? "");
      return null;
    }
    case "get_ui_state":
      return state.uiState[String(args.key)] ?? null;
    case "set_ui_state":
      state.uiState[String(args.key)] = String(args.value ?? "");
      return null;
    case "get_ai_settings":
      return { ...state.aiSettings };
    case "save_ai_settings":
      state.aiSettings = { ...state.aiSettings, ...(args.settings as object) };
      return null;
    case "list_audit_events":
      return state.audits;
    case "list_builtin_danger_rules":
      return BUILTIN_DANGER;
    case "list_quick_commands":
      return state.quickCommands;
    case "save_quick_commands":
      state.quickCommands = (args.commands as typeof state.quickCommands) ?? state.quickCommands;
      return null;
    case "register_rdp_frame_channel": {
      const ch = args.channel as string | { id?: number };
      if (typeof ch === "string" && ch.startsWith("__CHANNEL__:")) {
        rdpChannelCbId = Number(ch.slice("__CHANNEL__:".length));
      } else if (ch && typeof ch === "object" && typeof ch.id === "number") {
        rdpChannelCbId = ch.id;
      }
      return null;
    }
    case "connect_server": {
      const srv = state.catalog.servers.find((s) => s.id === args.serverId);
      if (!srv) throw new Error("服务器不存在");
      const sessionId = crypto.randomUUID();
      const protocol = srv.protocol === "Ssh" || srv.osType === "Linux" ? "ssh" : "rdp";
      if (protocol === "rdp") {
        startMockRdpLoop(sessionId, Number(args.width) || 1280, Number(args.height) || 720);
      } else {
        startMockSshLoop(sessionId, srv.name);
      }
      return {
        sessionId,
        serverId: srv.id,
        title: srv.name,
        host: srv.host,
        port: srv.port,
        protocol,
        colorTag: srv.settingsJson ? JSON.parse(srv.settingsJson).colorTag ?? null : null,
      };
    }
    case "krp_connect_server":
    case "krp_quick_connect":
    case "krp_connect":
      return {
        wsUrl: "",
        ticket: "mock-ticket",
        hostId: String(args.sessionId ?? "gpu-workstation-01"),
        remoteHostId: "kuku-gpu-01",
        hostName: "STUDIO-GPU-WORKSTATION",
        hostPlatform: "windows",
        hostPubkeyHex: "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899",
        hostFingerprint: "AABB-CCDD-EEFF",
        targetId: "display-0",
        targets: [
          {
            id: "display-0",
            name: "主显示器 4K (3840×2160)",
            status: "online",
            width: 3840,
            height: 2160,
            refreshRate: 60,
            isVirtual: false,
            supportsVirtualDisplay: true,
            virtualDisplayReady: true,
          },
          {
            id: "display-1",
            name: "副屏 1080p (1920×1080)",
            status: "online",
            width: 1920,
            height: 1080,
            refreshRate: 60,
            isVirtual: false,
            supportsVirtualDisplay: true,
            virtualDisplayReady: true,
          },
        ],
        transportLabel: "局域网直连",
        encryptionLabel: "端到端全加密",
        isE2ee: true,
        enableAudio: true,
        preferYuv444: false,
        targetFps: 60,
        cursorCapture: false,
        missingPermissionsHint: null,
      };
    case "krp_get_input_diagnostics":
      return {
        connected: true,
        udpActive: true,
        targetId: "display-0",
        cursorCapture: false,
        cursorShape: 0,
        cursorVisible: true,
        lastInputAckGen: 1,
        lastInputAckSeq: 1,
        lastInputAckStatus: "acked",
      };
    case "krp_refresh_targets":
      return [
        {
          id: "display-0",
          name: "主显示器 4K (3840×2160)",
          status: "online",
          width: 3840,
          height: 2160,
          refreshRate: 60,
          isVirtual: false,
          supportsVirtualDisplay: true,
          virtualDisplayReady: true,
        },
      ];
    case "krp_list_display_modes":
      return {
        targetId: String(args.targetId ?? "display-0"),
        currentWidth: 1920,
        currentHeight: 1080,
        originalWidth: 1920,
        originalHeight: 1080,
        modes: [
          { width: 3840, height: 2160, isNative: true, hasHiDpi: true, hasLoDpi: true },
          { width: 2560, height: 1440, isNative: false, hasHiDpi: true, hasLoDpi: true },
          { width: 1920, height: 1080, isNative: false, hasHiDpi: false, hasLoDpi: true },
          { width: 1600, height: 900, isNative: false, hasHiDpi: false, hasLoDpi: true },
        ],
        currentHiDpi: false,
        supportsHiDpi: true,
        currentScalePercent: 100,
        recommendedScalePercent: 125,
        scaleOptions: [100, 125, 150, 200],
      };
    case "krp_set_display_resolution":
      return `${args.width ?? 0}x${args.height ?? 0}`;
    case "krp_create_virtual_display":
      return [
        {
          id: "display-0",
          name: "主显示器",
          status: "online",
          width: 1920,
          height: 1080,
          refreshRate: 60,
          isVirtual: false,
          supportsVirtualDisplay: true,
          virtualDisplayReady: true,
        },
        {
          id: "virtual-1",
          name: String(args.name ?? "KuKu 虚拟显示器"),
          status: "online",
          width: Number(args.width ?? 1920),
          height: Number(args.height ?? 1080),
          refreshRate: Number(args.refreshRate ?? 60),
          isVirtual: true,
          supportsVirtualDisplay: true,
          virtualDisplayReady: true,
        },
      ];
    case "krp_remove_virtual_display":
      return [
        {
          id: "display-0",
          name: "主显示器",
          status: "online",
          width: 1920,
          height: 1080,
          refreshRate: 60,
          isVirtual: false,
          supportsVirtualDisplay: true,
          virtualDisplayReady: true,
        },
      ];
    case "krp_set_cursor_capture":
    case "krp_send_pointer":
    case "krp_send_hid_key":
    case "krp_send_wheel":
    case "krp_send_text_commit":
    case "krp_release_all_inputs":
      return null;
    case "krp_scan_lan":
      return [
        {
          addr: "203.0.113.88",
          hostId: "kuku-gpu-01",
          hostName: "STUDIO-GPU-WORKSTATION",
          platform: "windows",
          krpPort: 17582,
          requiresPin: false,
          targetCount: 2,
        },
        {
          addr: "203.0.113.92",
          hostId: "kuku-mac-02",
          hostName: "MAC-STUDIO-M4",
          platform: "macos",
          krpPort: 17582,
          requiresPin: true,
          targetCount: 1,
        },
      ] satisfies KrpDiscoveredPeer[];
    case "krp_request_keyframe":
    case "krp_subscribe_rgba_fallback":
    case "krp_retrust_host_key":
    case "delete_krp_known_host":
    case "take_pending_launch_intent":
      return null;
    case "upsert_quick_command": {
      const cmd = args.command as (typeof state.quickCommands)[number];
      const idx = state.quickCommands.findIndex((q) => q.id === cmd.id);
      if (idx >= 0) state.quickCommands[idx] = cmd;
      else state.quickCommands.push(cmd);
      return state.quickCommands.filter((q) => !q.serverId || q.serverId === cmd.serverId);
    }
    case "delete_quick_command": {
      const id = String(args.id ?? "");
      const sid = (args.serverId as string | null | undefined) ?? null;
      state.quickCommands = state.quickCommands.filter((q) => q.id !== id);
      return state.quickCommands.filter((q) => !q.serverId || q.serverId === sid);
    }
    case "validate_danger_regex": {
      const pattern = String(args.pattern ?? "").trim();
      if (!pattern) throw new Error("正则表达式不能为空。");
      new RegExp(pattern.replace(/^\(\?[imsx]+\)/, ""));
      return null;
    }
    case "krp_push_local_clipboard":
      return true;
    case "probe_server_port":
      return { host: String(args.host), port: Number(args.port), reachable: true, latencyMs: 3 };
    case "ssh_input": {
      const sid = String(args.sessionId);
      const text = String(args.text ?? "");
      if (text.includes("rm -rf /") && !args.bypassDanger) {
        emitAppEvent({
          type: "dangerCommandBlocked",
          sessionId: sid,
          command: text.trim(),
          ruleName: "递归强制删除",
          description: "递归强制删除文件或目录，误删不可恢复。",
          critical: true,
        });
        return false;
      }
      emitAppEvent({
        type: "sshOutput",
        sessionId: sid,
        dataUtf8Lossy: text.replace(/\r/g, "\r\n"),
      });
      return true;
    }
    case "sftp_list_local_dir":
      return {
        cwd: "D:\\DeskHub\\configs",
        entries: [
          { name: "nginx.conf", path: "D:\\DeskHub\\configs\\nginx.conf", isDir: false, isSymlink: false, size: 4280, permissions: 0o644, permissionsText: "-rw-r--r--", modifiedEpochSecs: 1765900000 },
          { name: "deploy.sh", path: "D:\\DeskHub\\configs\\deploy.sh", isDir: false, isSymlink: false, size: 1520, permissions: 0o755, permissionsText: "-rwxr-xr-x", modifiedEpochSecs: 1765900100 },
        ],
      } satisfies SftpDirListing;
    case "sftp_list_dir":
      return {
        cwd: String(args.path || "/etc/nginx"),
        entries: [
          { name: "sites-enabled", path: "/etc/nginx/sites-enabled", isDir: true, isSymlink: false, size: 4096, permissions: 0o755, permissionsText: "drwxr-xr-x", modifiedEpochSecs: 1765900000 },
          { name: "nginx.conf", path: "/etc/nginx/nginx.conf", isDir: false, isSymlink: false, size: 3912, permissions: 0o644, permissionsText: "-rw-r--r--", modifiedEpochSecs: 1765900000 },
          { name: "proxy_params", path: "/etc/nginx/proxy_params", isDir: false, isSymlink: false, size: 842, permissions: 0o644, permissionsText: "-rw-r--r--", modifiedEpochSecs: 1765900000 },
        ],
      } satisfies SftpDirListing;
    case "ai_send_prompt": {
      const sid = String(args.sessionId);
      const runId = crypto.randomUUID();
      setTimeout(() => {
        emitAppEvent({ type: "aiAgentEvent", sessionId: sid, event: { kind: "turnStarted", runId } });
        emitAppEvent({
          type: "aiAgentEvent",
          sessionId: sid,
          event: { kind: "reasoningDelta", runId, delta: "正在检查 /etc/nginx/nginx.conf 的 worker_connections 与 gzip 配置..." },
        });
        emitAppEvent({
          type: "aiAgentEvent",
          sessionId: sid,
          event: { kind: "toolStarted", runId, callId: "c1", toolName: "remote_read", arguments: '{"path":"/etc/nginx/nginx.conf"}' },
        });
        setTimeout(() => {
          emitAppEvent({
            type: "aiAgentEvent",
            sessionId: sid,
            event: {
              kind: "toolFinished",
              runId,
              callId: "c1",
              toolName: "remote_read",
              success: true,
              outputPreview: "worker_processes auto;\nevents { worker_connections 1024; }",
            },
          });
          emitAppEvent({
            type: "aiAgentEvent",
            sessionId: sid,
            event: {
              kind: "contentDelta",
              runId,
              delta:
                "已审计 `/etc/nginx/nginx.conf`：\n1. 当前 `worker_connections` 偏低（1024），建议调优至 `4096`。\n2. 建议开启 `server_tokens off;` 避免暴露版本号。",
            },
          });
          emitAppEvent({
            type: "aiAgentEvent",
            sessionId: sid,
            event: { kind: "usageUpdated", runId, usedTokens: 1840, contextWindow: 128000 },
          });
          emitAppEvent({
            type: "aiAgentEvent",
            sessionId: sid,
            event: { kind: "turnFinished", runId, aborted: false, error: null },
          });
        }, 250);
      }, 100);
      return runId;
    }
    case "upsert_server": {
      const req = args.req as Record<string, unknown>;
      const cleanName = String(req.name ?? "").trim();
      const cleanHost = String(req.host ?? "").trim();
      if (!cleanName) throw new Error("服务器显示名称不能为空。");
      if (!cleanHost) throw new Error("服务器主机地址不能为空。");
      const id = (req.id as string) || crypto.randomUUID();
      const idx = state.catalog.servers.findIndex((s) => s.id === id);
      const item = {
        id,
        groupId: (req.groupId as string) || G_PROD,
        name: cleanName,
        host: cleanHost,
        port: Number(req.port) || 3389,
        osType: (req.osType as "Windows" | "Linux") || "Windows",
        protocol: (req.protocol as "Auto" | "Rdp" | "Ssh" | "Krp") || "Auto",
        notes: (req.notes as string) ?? null,
        tagsJson: (req.tagsJson as string) ?? null,
        credentialProfileId: (req.credentialProfileId as string) ?? null,
        gatewayProfileId: (req.gatewayProfileId as string) ?? null,
        settingsJson: (req.settingsJson as string) ?? null,
        sortOrder: 0,
        createdAt: nowIso,
        updatedAt: nowIso,
      };
      if (idx >= 0) state.catalog.servers[idx] = item;
      else state.catalog.servers.push(item);
      emitAppEvent({ type: "catalogChanged" });
      return id;
    }
    case "set_favorite": {
      const id = String(args.serverId);
      if (args.favorite) {
        if (!state.catalog.favorites.includes(id)) state.catalog.favorites.push(id);
      } else {
        state.catalog.favorites = state.catalog.favorites.filter((x) => x !== id);
      }
      emitAppEvent({ type: "catalogChanged" });
      return null;
    }
    case "disconnect_rdp":
    case "disconnect_ssh":
    case "disconnect_krp": {
      const sid = String(args.sessionId);
      const t = activeTimers.get(sid);
      if (t !== undefined) {
        window.clearInterval(t);
        activeTimers.delete(sid);
      }
      return null;
    }
    case "open_folder_in_explorer":
      return `D:\\DeskHub\\${String(args.kind || "data")}`;
    case "web_server_status":
    case "web_server_start":
    case "web_server_stop":
    case "web_server_set_password":
    case "web_server_save_config":
      return {
        running: false,
        bindHost: "0.0.0.0",
        port: 17888,
        boundAddr: null,
        tlsEnabled: false,
        autoStart: false,
        hasPassword: false,
        activeSessions: 0,
        accessUrls: [],
        tlsCertPath: null,
        tlsKeyPath: null,
        lastError: null,
      };
    case "web_server_kick_sessions":
      return 0;
    case "get_rdp_stream_endpoint":
      return null;
    case "rdp_sync_local_clipboard":
      return "text";
    case "rdp_save_screenshot":
      return "D:\\DeskHub\\screenshots\\WIN-ERP-01-20261217.png";
    case "set_immersive_fullscreen":
    case "rdp_mouse":
    case "rdp_key":
    case "rdp_resize":
    case "rdp_request_full_frame":
    case "ssh_resize":
    case "ai_set_safety_mode":
    case "write_clipboard":
      return null;
    default:
      return null;
  }
}

export function installDevTauriMockIfNeeded() {
  if ("__TAURI_INTERNALS__" in window) return;

  const w = window as unknown as Record<string, unknown>;
  w.__TAURI_INTERNALS__ = {
    metadata: {
      currentWindow: { label: "main" },
      currentWebview: { label: "main", windowLabel: "main" },
    },
    transformCallback(cb: CallbackFn, once = false) {
      const id = nextCbId++;
      callbacks.set(id, (payload) => {
        if (once) callbacks.delete(id);
        cb(payload);
      });
      return id;
    },
    unregisterCallback(id: number) {
      callbacks.delete(id);
    },
    invoke: handleInvoke,
    convertFileSrc: (p: string) => p,
  };
  w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener(ev: string, id: number) {
      eventListeners.get(ev)?.delete(id);
    },
  };
}
