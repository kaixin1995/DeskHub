/**
 * DeskHub 浏览器 Web 远程工作台桥接层：
 * - 当页面直接由浏览器（LAN / 公网 HTTPS）打开而非运行在 Tauri WebView 内时，
 *   透明注入与 Tauri v2 100% 兼容的 `__TAURI_INTERNALS__` + `__TAURI_EVENT_PLUGIN_INTERNALS__`；
 * - 所有业务逻辑组件（资产目录 / 保险库 / RDP / SSH / SFTP / KRP / Pi AI Ops / 设置）无需重写；
 * - 通过 `/api/rpc/{cmd}`（带 `X-DeskHub-Rpc: 1` CSRF 头 + HttpOnly Cookie）调用后端能力；
 * - 通过 `/api/ws/events` 接收实时 `AppEvent` 与 Zlib 压缩 RDP 脏矩形二进制帧（浏览器原生 C++ `DecompressionStream("deflate")` 解压，严格 FIFO 保序）。
 */

type CallbackFn = (payload: unknown) => void;

export interface WebAuthStatus {
  authenticated: boolean;
  hasPassword: boolean;
  version: string;
}

export interface WebLoginResult {
  ok: boolean;
  error?: string;
  retryAfterSecs?: number | null;
}

let webModeActive = false;
let nextCbId = 1;
const callbacks = new Map<number, CallbackFn>();
const eventListeners = new Map<string, Set<number>>();
let rdpChannelCbId: number | null = null;
let rdpChannelSeq = 0;

let eventWs: WebSocket | null = null;
let eventWsWanted = false;
let eventWsRetryTimer: number | null = null;
let eventWsRetryAttempt = 0;
let rdpDecodeChain: Promise<void> = Promise.resolve();
let unauthorizedHandler: (() => void) | null = null;

/** 是否当前正运行在浏览器 Web 远程工作台模式（区别于原生 Tauri 桌面壳）。 */
export function isWebBrowserMode(): boolean {
  return webModeActive;
}

export function setWebUnauthorizedHandler(fn: (() => void) | null): void {
  unauthorizedHandler = fn;
}

function emitLocalEvent(event: string, payload: unknown): void {
  const set = eventListeners.get(event);
  if (!set) return;
  for (const id of Array.from(set)) {
    const fn = callbacks.get(id);
    if (fn) {
      fn({ event, id, payload });
    }
  }
}

async function decodeIncomingRdpFrame(rawBuf: ArrayBuffer): Promise<ArrayBuffer> {
  if (rawBuf.byteLength >= 8) {
    const hdr = new Uint8Array(rawBuf, 0, 4);
    // "DHZR" = 0x44, 0x48, 0x5A, 0x52 (RFC 1950 Zlib 压缩脏矩形帧)
    if (hdr[0] === 0x44 && hdr[1] === 0x48 && hdr[2] === 0x5a && hdr[3] === 0x52) {
      const compressed = rawBuf.slice(8);
      if (typeof DecompressionStream !== "undefined") {
        const ds = new DecompressionStream("deflate");
        const stream = new Blob([compressed]).stream().pipeThrough(ds);
        return await new Response(stream).arrayBuffer();
      }
      throw new Error("当前浏览器不支持 DecompressionStream，请升级 Chrome / Edge / Safari / Firefox。");
    }
  }
  return rawBuf;
}

function enqueueRdpBinaryFrame(rawBuf: ArrayBuffer): void {
  rdpDecodeChain = rdpDecodeChain
    .then(async () => {
      if (rdpChannelCbId === null) return;
      const cb = callbacks.get(rdpChannelCbId);
      if (!cb) return;
      const decoded = await decodeIncomingRdpFrame(rawBuf);
      cb({ index: rdpChannelSeq++, message: decoded });
    })
    .catch(() => {
      // 单帧损坏时忽略，避免阻塞后续帧链
    });
}

export function connectWebEventSocket(): void {
  if (!webModeActive) return;
  eventWsWanted = true;
  if (eventWs && (eventWs.readyState === WebSocket.OPEN || eventWs.readyState === WebSocket.CONNECTING)) {
    return;
  }
  if (eventWsRetryTimer !== null) {
    window.clearTimeout(eventWsRetryTimer);
    eventWsRetryTimer = null;
  }

  const wsProto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${wsProto}//${window.location.host}/api/ws/events`);
  ws.binaryType = "arraybuffer";
  eventWs = ws;

  ws.onopen = () => {
    eventWsRetryAttempt = 0;
  };

  ws.onmessage = (ev) => {
    if (typeof ev.data === "string") {
      try {
        const parsed = JSON.parse(ev.data);
        emitLocalEvent("deskhub://event", parsed);
      } catch {
        // ignore malformed json
      }
      return;
    }
    if (ev.data instanceof ArrayBuffer) {
      enqueueRdpBinaryFrame(ev.data);
    }
  };

  ws.onclose = (ev) => {
    if (eventWs === ws) {
      eventWs = null;
    }
    if (!eventWsWanted) return;
    // 1008 / 4401 表示会话失效
    if (ev.code === 1008 || ev.code === 4401) {
      unauthorizedHandler?.();
      return;
    }
    eventWsRetryAttempt += 1;
    const delay = Math.min(5000, 500 * Math.pow(1.6, Math.min(eventWsRetryAttempt, 6)));
    eventWsRetryTimer = window.setTimeout(() => {
      eventWsRetryTimer = null;
      if (eventWsWanted) connectWebEventSocket();
    }, delay);
  };

  ws.onerror = () => {
    // onclose 将负责退避重连
  };
}

export function disconnectWebEventSocket(): void {
  eventWsWanted = false;
  if (eventWsRetryTimer !== null) {
    window.clearTimeout(eventWsRetryTimer);
    eventWsRetryTimer = null;
  }
  if (eventWs) {
    try {
      eventWs.close();
    } catch {
      // ignore
    }
    eventWs = null;
  }
}

export async function probeWebServerAuthStatus(): Promise<WebAuthStatus | null> {
  try {
    const resp = await fetch("/api/auth/status", {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
    });
    if (!resp.ok) return null;
    const ct = resp.headers.get("content-type") ?? "";
    if (!ct.toLowerCase().includes("application/json")) return null;
    const data = (await resp.json()) as Partial<WebAuthStatus>;
    if (typeof data.authenticated !== "boolean") return null;
    return {
      authenticated: data.authenticated,
      hasPassword: Boolean(data.hasPassword),
      version: typeof data.version === "string" ? data.version : "2.0.0",
    };
  } catch {
    return null;
  }
}

export async function webLogin(password: string): Promise<WebLoginResult> {
  try {
    const resp = await fetch("/api/auth/login", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ password }),
    });
    const data = (await resp.json().catch(() => ({}))) as {
      authenticated?: boolean;
      error?: string;
      retryAfterSecs?: number | null;
    };
    if (resp.ok && data.authenticated) {
      return { ok: true };
    }
    return {
      ok: false,
      error: data.error || `登录失败（HTTP ${resp.status}）`,
      retryAfterSecs: data.retryAfterSecs ?? null,
    };
  } catch (err) {
    return { ok: false, error: `无法连接 DeskHub Web 服务端：${String(err)}` };
  }
}

export async function webLogout(): Promise<void> {
  disconnectWebEventSocket();
  try {
    await fetch("/api/auth/logout", {
      method: "POST",
      credentials: "same-origin",
    });
  } catch {
    // ignore network failure on logout
  }
}

async function rpcCall(cmd: string, args: Record<string, unknown>): Promise<unknown> {
  const resp = await fetch(`/api/rpc/${encodeURIComponent(cmd)}`, {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      "X-DeskHub-Rpc": "1",
    },
    body: JSON.stringify(args ?? {}),
  });

  if (resp.status === 401) {
    disconnectWebEventSocket();
    unauthorizedHandler?.();
    throw new Error("Web 登录会话已过期或已注销，请重新登录。");
  }

  const text = await resp.text();
  let parsed: unknown = null;
  if (text.length > 0) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = text;
    }
  }

  if (!resp.ok) {
    const errMsg =
      parsed && typeof parsed === "object" && "error" in parsed
        ? String((parsed as { error: unknown }).error)
        : typeof parsed === "string" && parsed.trim()
        ? parsed
        : `请求 ${cmd} 失败（HTTP ${resp.status}）`;
    throw new Error(errMsg);
  }
  return parsed;
}

function triggerBrowserPngDownload(title: string, pngBase64: string): void {
  try {
    const safeTitle = title.replace(/[^a-zA-Z0-9_\-\u4e00-\u9fa5]/g, "_").slice(0, 40) || "screenshot";
    const ts = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
    const a = document.createElement("a");
    a.href = `data:image/png;base64,${pngBase64}`;
    a.download = `${safeTitle}-${ts}.png`;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
  } catch {
    // ignore browser download block
  }
}

async function tryReadBrowserClipboard(): Promise<string | null> {
  try {
    if (navigator.clipboard && typeof navigator.clipboard.readText === "function") {
      const txt = await navigator.clipboard.readText();
      return txt || null;
    }
  } catch {
    // HTTP 非安全上下文或用户未授权剪贴板读取时静默回退
  }
  return null;
}

async function handleWebInvoke(cmd: string, args: Record<string, unknown> = {}): Promise<unknown> {
  // 1. Tauri v2 事件订阅插件兼容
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

  // 2. Tauri v2 窗口 API 兼容（浏览器中优雅降级）
  if (cmd.startsWith("plugin:window|")) {
    if (cmd.endsWith("is_maximized")) return false;
    if (cmd.endsWith("is_fullscreen")) return Boolean(document.fullscreenElement);
    return null;
  }

  // 3. 浏览器侧本地增强拦截
  switch (cmd) {
    case "register_rdp_frame_channel": {
      const ch = args.channel as string | { id?: number };
      if (typeof ch === "string" && ch.startsWith("__CHANNEL__:")) {
        rdpChannelCbId = Number(ch.slice("__CHANNEL__:".length));
      } else if (ch && typeof ch === "object" && typeof ch.id === "number") {
        rdpChannelCbId = ch.id;
      }
      return null;
    }
    case "set_immersive_fullscreen": {
      const enabled = Boolean(args.enabled);
      try {
        if (enabled && !document.fullscreenElement && document.documentElement.requestFullscreen) {
          await document.documentElement.requestFullscreen();
        } else if (!enabled && document.fullscreenElement && document.exitFullscreen) {
          await document.exitFullscreen();
        }
      } catch {
        // 浏览器可能限制非手势触发的全屏请求，前端仍会切换沉浸布局
      }
      return null;
    }
    case "detach_session_window": {
      const params = new URLSearchParams();
      params.set("detached", "1");
      if (args.sessionId) params.set("sessionId", String(args.sessionId));
      if (args.protocol) params.set("protocol", String(args.protocol));
      if (args.title) params.set("title", String(args.title));
      if (args.serverId) params.set("serverId", String(args.serverId));
      if (args.host) params.set("host", String(args.host));
      if (args.port) params.set("port", String(args.port));
      if (args.width) params.set("width", String(args.width));
      if (args.height) params.set("height", String(args.height));
      if (args.initialState) params.set("state", String(args.initialState));
      const url = `${window.location.origin}/?${params.toString()}`;
      window.open(url, "_blank", "noopener");
      return `web-detached-${String(args.sessionId ?? "").slice(0, 8)}`;
    }
    case "confirm_app_close":
      return null;
    case "pick_open_file":
    case "pick_save_file":
      throw new Error("浏览器模式下请使用 Web 上传/下载入口，本地路径选择器仅限桌面端。");
    case "read_clipboard": {
      const browserText = await tryReadBrowserClipboard();
      if (browserText !== null) return browserText;
      return await rpcCall(cmd, args);
    }
    case "write_clipboard": {
      const text = String(args.text ?? "");
      try {
        if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
          await navigator.clipboard.writeText(text);
          return null;
        }
      } catch {
        // ignore
      }
      return null;
    }
    case "rdp_sync_local_clipboard":
    case "krp_push_local_clipboard": {
      const browserText = await tryReadBrowserClipboard();
      return await rpcCall(cmd, browserText !== null ? { ...args, text: browserText } : args);
    }
    case "save_canvas_png": {
      const title = String(args.title ?? "screenshot");
      const pngBase64 = String(args.pngBase64 ?? "");
      if (pngBase64) {
        triggerBrowserPngDownload(title, pngBase64);
      }
      return await rpcCall(cmd, args);
    }
    default:
      return await rpcCall(cmd, args);
  }
}

/** 将浏览器环境注册为 DeskHub Web 工作台并注入 `__TAURI_INTERNALS__` 兼容桥。 */
export function installWebTauriBridge(): void {
  if ("__TAURI_INTERNALS__" in window) return;
  webModeActive = true;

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
    invoke: handleWebInvoke,
    convertFileSrc: (p: string) => p,
  };
  w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener(ev: string, id: number) {
      eventListeners.get(ev)?.delete(id);
    },
  };
}

/** 构造浏览器直下远端 SFTP 文件的 URL。 */
export function buildWebSftpDownloadUrl(sessionId: string, remotePath: string): string {
  const qs = new URLSearchParams({ sessionId, remotePath });
  return `/api/sftp/download?${qs.toString()}`;
}

/** 通过浏览器 Multipart 直传本地文件到远端 SFTP 目录。 */
export async function uploadFileToRemoteSftpViaWeb(
  sessionId: string,
  remoteDir: string,
  file: File
): Promise<{ remotePath: string; bytes: number }> {
  const fd = new FormData();
  fd.append("sessionId", sessionId);
  fd.append("remoteDir", remoteDir);
  fd.append("file", file, file.name);
  const resp = await fetch("/api/sftp/upload", {
    method: "POST",
    credentials: "same-origin",
    headers: { "X-DeskHub-Rpc": "1" },
    body: fd,
  });
  if (resp.status === 401) {
    disconnectWebEventSocket();
    unauthorizedHandler?.();
    throw new Error("Web 会话已失效，请重新登录。");
  }
  const data = (await resp.json().catch(() => ({}))) as {
    remotePath?: string;
    bytes?: number;
    error?: string;
  };
  if (!resp.ok) {
    throw new Error(data.error || `上传失败（HTTP ${resp.status}）`);
  }
  return {
    remotePath: data.remotePath || `${remoteDir}/${file.name}`,
    bytes: Number(data.bytes ?? file.size),
  };
}
