import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  ArrowRight,
  BookmarkPlus,
  Camera,
  Clock,
  Columns2,
  ExternalLink,
  Globe,
  Grid2x2,
  KeyRound,
  LayoutGrid,
  Lock,
  LogOut,
  Maximize2,
  Minus,
  Monitor,
  Moon,
  Network,
  PanelLeft,
  Pause,
  Play,
  Plus,
  Radar,
  RefreshCw,
  Rows2,
  Search,
  Settings,
  ShieldCheck,
  Sparkles,
  Square,
  Star,
  Sun,
  Wifi,
  X,
  Zap,
} from "lucide-react";
import { decodeBinaryRdpPacket } from "./api";
import { startDesktopRdpStream } from "./rdpStreamClient";
import type { DecodedRdpDirtyRect } from "./RdpCanvasPane";
import { TuxIcon } from "./icons/TuxIcon";
import { KrpStageCanvas } from "./krp/KrpStageCanvas";
import { CatalogDrawer } from "./components/CatalogDrawer";
import { FullscreenOverlay } from "./components/FullscreenOverlay";
import {
  BatchAddModal,
  CloseConfirmModal,
  CredentialManagerModal,
  DangerCommandModal,
  GatewayManagerModal,
  GroupEditModal,
  HostKeyPromptModal,
  KrpDynamicAuthModal,
  KrpHostKeyChangedModal,
  QuickJumpModal,
  RdpAuthPromptModal,
  RelayManagerModal,
  ServerEditModal,
  SmartGroupManagerModal,
  SshAuthPromptModal,
  type RdpAuthPromptData,
  type SshAuthPromptData,
} from "./components/Modals";
import { RdpWorkbench } from "./components/RdpWorkbench";
import { SettingsView } from "./components/SettingsView";
import { SshWorkbench } from "./components/SshWorkbench";
import { VaultLockScreen } from "./components/VaultLockScreen";
import { isWebBrowserMode, webLogout } from "./web/webBridge";
import {
  COLOR_TAG_DOT,
  effectiveProtocol,
  parseColorTag,
  parseHostPort,
  type AgentEvent,
  type AppEvent,
  type CatalogSnapshot,
  type ConnectedSessionDescriptor,
  type FullscreenBarPosition,
  type FullscreenTriggerMode,
  type HostSystemInfo,
  type KrpAuthPendingEvent,
  type KrpDiscoveredPeer,
  type KrpFrameWsEndpoint,
  type KrpHostKeyChangedNotice,
  type KrpQuickConnectParams,
  type LayoutMode,
  type PortProbeResult,
  type RemoteSessionState,
  type RuntimeInfo,
  type SafetyMode,
  type ServerGroup,
  type ServerItem,
  type SessionTab,
  type SftpTransferProgress,
  type SshResourceFrame,
  type SshSessionSnapshot,
  type VaultStatus,
} from "./types";

type MainView = "workspace" | "overview" | "settings";

type TabContextMenu = {
  x: number;
  y: number;
  tabId: string;
} | null;

type HostKeyPromptState = {
  promptId: string;
  info: { host: string; port: number; keyType: string; fingerprintSha256: string };
  isChanged: boolean;
  previousFingerprint?: string | null;
};

type DangerPromptState = {
  sessionId: string;
  command: string;
  ruleName: string;
  description: string;
  critical: boolean;
  isMultiline?: boolean;
  fullInput?: string;
};

function parseDetachedParams(): {
  detached: boolean;
  sessionId: string;
  protocol: "rdp" | "ssh" | "krp";
  title: string;
  serverId: string | null;
  host: string;
  port: number;
  width: number;
  height: number;
  initialState: RemoteSessionState;
  theme: "light" | "dark" | "system";
} | null {
  const sp = new URLSearchParams(window.location.search);
  if (sp.get("detached") !== "1") return null;
  const sessionId = sp.get("sessionId") ?? "";
  if (!sessionId) return null;
  const rawProto = (sp.get("protocol") ?? "rdp").toLowerCase();
  const protocol: "rdp" | "ssh" | "krp" =
    rawProto === "ssh" ? "ssh" : rawProto === "krp" ? "krp" : "rdp";
  const defaultPort = protocol === "ssh" ? 22 : protocol === "krp" ? 17582 : 3389;
  const parsedPort = Number(sp.get("port"));
  const parsedW = Number(sp.get("width"));
  const parsedH = Number(sp.get("height"));
  const rawState = sp.get("state") ?? "Connected";
  const validStates: RemoteSessionState[] = [
    "Idle",
    "Connecting",
    "Connected",
    "Disconnecting",
    "Disconnected",
    "Reconnecting",
    "Failed",
  ];
  const initialState: RemoteSessionState = validStates.includes(rawState as RemoteSessionState)
    ? (rawState as RemoteSessionState)
    : "Connected";
  const rawTheme = (sp.get("theme") ?? "dark").toLowerCase();
  const theme: "light" | "dark" | "system" =
    rawTheme === "light" ? "light" : rawTheme === "system" ? "system" : "dark";
  return {
    detached: true,
    sessionId,
    protocol,
    title: sp.get("title") || "独立会话",
    serverId: sp.get("serverId"),
    host: sp.get("host") || "",
    port: Number.isInteger(parsedPort) && parsedPort > 0 && parsedPort <= 65535 ? parsedPort : defaultPort,
    width: Number.isInteger(parsedW) && parsedW >= 320 ? parsedW : 1280,
    height: Number.isInteger(parsedH) && parsedH >= 240 ? parsedH : 720,
    initialState,
    theme,
  };
}

function parseQuickTarget(
  raw: string,
  defaultPort: number
): { host: string; port: number; user?: string } | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let user: string | undefined;
  let hostPart = trimmed;
  // 使用 lastIndexOf 支持 UPN 邮箱用户名（如 alice@corp.com@10.0.0.5:3389）
  const atIdx = trimmed.lastIndexOf("@");
  if (atIdx > 0) {
    user = trimmed.slice(0, atIdx).trim() || undefined;
    hostPart = trimmed.slice(atIdx + 1).trim();
  }
  const hp = parseHostPort(hostPart, defaultPort);
  if (!hp) return null;
  return { host: hp.host, port: hp.port, user };
}

function ProtocolBadgeIcon({ protocol, size = 13 }: { protocol: "rdp" | "ssh" | "krp"; size?: number }) {
  if (protocol === "ssh") return <TuxIcon size={size} className="text-emerald-400 shrink-0" />;
  if (protocol === "krp") return <Wifi size={size} className="text-violet-400 shrink-0" />;
  return <Monitor size={size} className="text-sky-400 shrink-0" />;
}

// =========================================================================
// 拆出独立会话窗口模式（共享 WebView2 UserDataFolder，零断线承接 RDP/SSH/KRP）
// =========================================================================

const DetachedSessionApp: React.FC<{
  sessionId: string;
  protocol: "rdp" | "ssh" | "krp";
  title: string;
  serverId: string | null;
  host: string;
  port: number;
  width: number;
  height: number;
  initialState: RemoteSessionState;
  initialTheme: "light" | "dark" | "system";
}> = ({
  sessionId,
  protocol,
  title,
  serverId,
  host,
  port,
  width,
  height,
  initialState,
  initialTheme,
}) => {
  const appWin = useMemo(() => getCurrentWindow(), []);
  // 首帧同步套用主题，避免独立窗口闪白/闪黑
  useMemo(() => {
    const isLight =
      initialTheme === "light" ||
      (initialTheme === "system" && window.matchMedia("(prefers-color-scheme: light)").matches);
    if (isLight) document.documentElement.dataset.theme = "light";
    else delete document.documentElement.dataset.theme;
  }, [initialTheme]);
  const rdpHandlersRef = useRef<Map<string, (rect: DecodedRdpDirtyRect) => void>>(new Map());
  const sshOutputHandlersRef = useRef<Map<string, (text: string) => void>>(new Map());
  const sshOutputBacklogRef = useRef<Map<string, string[]>>(new Map());
  const aiHandlersRef = useRef<Map<string, (ev: AgentEvent) => void>>(new Map());
  const themePrefRef = useRef<string>(initialTheme);
  const fullscreenMonitorRef = useRef<string>("auto");

  const [tab, setTab] = useState<SessionTab>({
    id: sessionId,
    serverId,
    protocol,
    title,
    host,
    port,
    state: initialState,
    desktopWidth: width,
    desktopHeight: height,
    krpEndpoint: null,
  });
  const [cwd, setCwd] = useState("~");
  const [hostInfo, setHostInfo] = useState<HostSystemInfo | null>(null);
  const [resources, setResources] = useState<SshResourceFrame[]>([]);
  const [transfers, setTransfers] = useState<SftpTransferProgress[]>([]);
  const [defaultSafetyMode, setDefaultSafetyMode] = useState<SafetyMode>("copilot");
  const [hostKeyQueue, setHostKeyQueue] = useState<HostKeyPromptState[]>([]);
  const [rdpAuthQueue, setRdpAuthQueue] = useState<RdpAuthPromptData[]>([]);
  const [sshAuthQueue, setSshAuthQueue] = useState<SshAuthPromptData[]>([]);
  const [dangerQueue, setDangerQueue] = useState<DangerPromptState[]>([]);
  const [krpAuthQueue, setKrpAuthQueue] = useState<KrpAuthPendingEvent[]>([]);
  const [krpHostKeyNotice, setKrpHostKeyNotice] = useState<KrpHostKeyChangedNotice | null>(null);
  const [krpRetrustBusy, setKrpRetrustBusy] = useState(false);
  const [ticketError, setTicketError] = useState<string | null>(null);
  const [fullscreen, setFullscreen] = useState(false);
  const [fsPinned, setFsPinned] = useState(false);
  const [fsPosition, setFsPosition] = useState<FullscreenBarPosition>("top");
  const [fsTriggerMode, setFsTriggerMode] = useState<FullscreenTriggerMode>("handle");
  const [isMaximized, setIsMaximized] = useState(false);
  const [titlebarControlSlot, setTitlebarControlSlot] = useState<HTMLDivElement | null>(null);
  const [toast, setToast] = useState<string | null>(null);

  const notify = useCallback((msg: string) => {
    setToast(msg);
  }, []);

  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(() => setToast(null), 3200);
    return () => window.clearTimeout(t);
  }, [toast]);

  const registerFrameHandler = useCallback(
    (sid: string, handler: (rect: DecodedRdpDirtyRect) => void) => {
      rdpHandlersRef.current.set(sid, handler);
      return () => {
        rdpHandlersRef.current.delete(sid);
      };
    },
    []
  );

  const registerOutputHandler = useCallback((sid: string, handler: (text: string) => void) => {
    sshOutputHandlersRef.current.set(sid, handler);
    const pending = sshOutputBacklogRef.current.get(sid);
    if (pending && pending.length > 0) {
      for (const chunk of pending) handler(chunk);
      sshOutputBacklogRef.current.delete(sid);
    }
    return () => {
      sshOutputHandlersRef.current.delete(sid);
    };
  }, []);

  const registerAgentHandler = useCallback((sid: string, handler: (ev: AgentEvent) => void) => {
    aiHandlersRef.current.set(sid, handler);
    return () => {
      aiHandlersRef.current.delete(sid);
    };
  }, []);

  const toggleFullscreen = useCallback(() => {
    setFullscreen((cur) => {
      const next = !cur;
      const monRaw = fullscreenMonitorRef.current;
      const parsedMon = monRaw && monRaw !== "auto" ? Number(monRaw) : NaN;
      const monitorIndex = Number.isInteger(parsedMon) && parsedMon >= 0 ? parsedMon : null;
      void invoke("set_immersive_fullscreen", { enabled: next, monitorIndex }).catch(() => {});
      return next;
    });
  }, []);

  const fetchKrpTicket = useCallback(
    (isCancelled?: () => boolean) => {
      setTicketError(null);
      void invoke<KrpFrameWsEndpoint>("krp_issue_ticket", { sessionId })
        .then((ep) => {
          if (isCancelled?.()) return;
          setTab((prev) => ({ ...prev, krpEndpoint: ep }));
        })
        .catch((err) => {
          if (isCancelled?.()) return;
          const msg = `KRP 热迁移票据签发失败：${String(err)}`;
          setTicketError(msg);
          notify(msg);
        });
    },
    [sessionId, notify]
  );

  const reconnectDetachedKrp = useCallback(async () => {
    if (!serverId) {
      notify("快速直连 KRP 独立窗口断开后请在主窗口重新发起连接");
      return;
    }
    try {
      setTab((prev) => ({ ...prev, state: "Connecting", statusMessage: "正在重新连接 KRP..." }));
      const ep = await invoke<KrpFrameWsEndpoint>("krp_connect_server", {
        serverId,
        sessionId,
      });
      setKrpAuthQueue([]);
      setTab((prev) => ({
        ...prev,
        state: "Connected",
        statusMessage: null,
        krpEndpoint: ep,
      }));
      notify("已重新连接 KuKu Remote");
    } catch (err) {
      setKrpAuthQueue([]);
      setTab((prev) => ({ ...prev, state: "Failed", statusMessage: String(err) }));
      notify(`KRP 重连失败：${String(err)}`);
    }
  }, [serverId, sessionId, notify]);

  // 注册二进制 RDP 帧通道 + KRP 单次热迁移票据 + SSH 快照回放 + 待处理提示同步 + 全局事件监听
  useEffect(() => {
    let cancelled = false;
    const mql = window.matchMedia("(prefers-color-scheme: light)");
    const applyTheme = () => {
      const pref = themePrefRef.current;
      const isLight = pref === "light" || (pref === "system" && mql.matches);
      if (isLight) document.documentElement.dataset.theme = "light";
      else delete document.documentElement.dataset.theme;
    };
    mql.addEventListener("change", applyTheme);

    const applySettingKey = (key: string, val: string) => {
      if (key === "ui.themePreference") {
        themePrefRef.current = val || "dark";
        applyTheme();
      } else if (key === "ui.aiSafetyMode") {
        if (val === "readonly" || val === "autonomous" || val === "copilot") {
          setDefaultSafetyMode(val);
        }
      } else if (key === "ui.barPosition") {
        if (val === "top" || val === "left" || val === "right") setFsPosition(val);
      } else if (key === "ui.barTriggerMode") {
        if (val === "handle" || val === "hotspot") setFsTriggerMode(val);
      } else if (key === "ui.barPinned") {
        setFsPinned(val === "1" || val === "true");
      } else if (key === "ui.fullscreenMonitor") {
        fullscreenMonitorRef.current = val || "auto";
      }
    };

    void invoke<Record<string, string>>("get_all_app_settings")
      .then((s) => {
        if (cancelled) return;
        for (const [k, v] of Object.entries(s)) {
          applySettingKey(k, v);
        }
      })
      .catch(() => {});

    void appWin
      .isMaximized()
      .then((m) => {
        if (!cancelled) setIsMaximized(m);
      })
      .catch(() => {});
    const unsubResize = appWin.onResized(async () => {
      try {
        setIsMaximized(await appWin.isMaximized());
      } catch {
        // ignore
      }
    });

    let stopRdpStream: (() => void) | null = null;
    if (protocol === "rdp") {
      stopRdpStream = startDesktopRdpStream((sid, rect) => {
        rdpHandlersRef.current.get(sid)?.(rect);
      });
      const ch = new Channel<ArrayBuffer>();
      ch.onmessage = (raw) => {
        const decoded = decodeBinaryRdpPacket(raw);
        if (!decoded) return;
        rdpHandlersRef.current.get(decoded.sessionId)?.(decoded.rect);
      };
      // 确保帧通道注册完成后立即拉取整帧，彻底杜绝独立窗口竞态黑屏
      void invoke("register_rdp_frame_channel", { channel: ch })
        .then(() => {
          if (!cancelled) {
            void invoke("rdp_request_full_frame", { sessionId }).catch(() => {});
          }
        })
        .catch(() => {});
    }
    if (protocol === "ssh") {
      // 回放最近 32KB 终端历史与 CWD / 主机信息，独立窗口拆出瞬间不黑屏空白
      void invoke<SshSessionSnapshot | null>("get_ssh_session_snapshot", { sessionId })
        .then((snap) => {
          if (cancelled || !snap) return;
          if (snap.cwd) setCwd(snap.cwd);
          if (snap.hostInfo) setHostInfo(snap.hostInfo);
          if (snap.scrollback) {
            const handler = sshOutputHandlersRef.current.get(sessionId);
            if (handler) {
              handler(snap.scrollback);
            } else {
              const list = sshOutputBacklogRef.current.get(sessionId) ?? [];
              list.unshift(snap.scrollback);
              sshOutputBacklogRef.current.set(sessionId, list);
            }
          }
        })
        .catch(() => {});
    }
    if (protocol === "krp") {
      fetchKrpTicket(() => cancelled);
    }

    const handlePendingEvent = (ev: AppEvent) => {
      if (ev.type === "rdpAuthPrompt" && ev.sessionId === sessionId) {
        setRdpAuthQueue((prev) =>
          prev.some((p) => p.promptId === ev.promptId)
            ? prev
            : [
                ...prev,
                {
                  sessionId: ev.sessionId,
                  promptId: ev.promptId,
                  serverId: ev.serverId,
                  title: ev.title,
                  host: ev.host,
                  port: ev.port,
                  username: ev.username,
                  domain: ev.domain,
                  isGateway: ev.isGateway,
                },
              ]
        );
      } else if (ev.type === "sshHostKeyPrompt" && ev.sessionId === sessionId) {
        setHostKeyQueue((prev) =>
          prev.some((p) => p.promptId === ev.promptId)
            ? prev
            : [
                ...prev,
                {
                  promptId: ev.promptId,
                  info: ev.info,
                  isChanged: ev.isChanged,
                  previousFingerprint: ev.previousFingerprint,
                },
              ]
        );
      } else if (ev.type === "sshAuthPrompt" && ev.sessionId === sessionId) {
        setSshAuthQueue((prev) =>
          prev.some((p) => p.promptId === ev.promptId)
            ? prev
            : [
                ...prev,
                {
                  sessionId: ev.sessionId,
                  promptId: ev.promptId,
                  serverId: ev.serverId,
                  title: ev.title,
                  host: ev.host,
                  port: ev.port,
                  username: ev.username,
                },
              ]
        );
      }
    };

    // 拉取拆出瞬间可能已挂起的交互式提示（避免主窗已卸载、独立窗尚未监听导致永久卡死）
    void invoke<AppEvent[]>("get_pending_session_prompts", { sessionId })
      .then((prompts) => {
        if (cancelled) return;
        for (const p of prompts) handlePendingEvent(p);
      })
      .catch(() => {});

    const unsubPromise = listen<AppEvent>("deskhub://event", (e) => {
      const ev = e.payload;
      if (ev.type === "settingsChanged") {
        applySettingKey(ev.key, ev.value);
      } else if (ev.type === "sessionStateChanged" && ev.sessionId === sessionId) {
        if (
          ev.protocol === "krp" &&
          (ev.state === "Connected" || ev.state === "Failed" || ev.state === "Disconnected")
        ) {
          setKrpAuthQueue([]);
        }
        setTab((prev) => ({
          ...prev,
          state: ev.state,
          statusMessage: ev.message ?? ev.disconnectLabel ?? null,
          reconnectInfo: null,
        }));
      } else if (ev.type === "rdpReconnectScheduled" && ev.sessionId === sessionId) {
        setTab((prev) => ({
          ...prev,
          state: "Reconnecting",
          reconnectInfo: {
            attempt: ev.attempt,
            maxAttempts: ev.maxAttempts,
            delaySecs: ev.delaySecs,
            paused: prev.reconnectPaused ?? false,
          },
        }));
      } else if (ev.type === "rdpDesktopResized" && ev.sessionId === sessionId) {
        setTab((prev) => ({ ...prev, desktopWidth: ev.width, desktopHeight: ev.height }));
      } else if (
        (ev.type === "rdpAuthPrompt" || ev.type === "sshHostKeyPrompt" || ev.type === "sshAuthPrompt") &&
        ev.sessionId === sessionId
      ) {
        handlePendingEvent(ev);
      } else if (ev.type === "sshOutput" && ev.sessionId === sessionId) {
        const handler = sshOutputHandlersRef.current.get(sessionId);
        if (handler) {
          handler(ev.dataUtf8Lossy);
        } else {
          const list = sshOutputBacklogRef.current.get(sessionId) ?? [];
          list.push(ev.dataUtf8Lossy);
          if (list.length > 200) list.shift();
          sshOutputBacklogRef.current.set(sessionId, list);
        }
      } else if (ev.type === "sshCwdChanged" && ev.sessionId === sessionId) {
        setCwd(ev.cwd);
      } else if (ev.type === "sshHostInfo" && ev.sessionId === sessionId) {
        setHostInfo(ev.info);
      } else if (ev.type === "sshResourceFrame" && ev.sessionId === sessionId) {
        setResources((prev) => [...prev.slice(-29), ev.frame]);
      } else if (ev.type === "sftpTransferProgress" && ev.sessionId === sessionId) {
        setTransfers((prev) => {
          const others = prev.filter((t) => t.transferId !== ev.progress.transferId);
          return [ev.progress, ...others].slice(0, 12);
        });
      } else if (ev.type === "dangerCommandBlocked" && ev.sessionId === sessionId) {
        setDangerQueue((prev) => [
          ...prev,
          {
            sessionId: ev.sessionId,
            command: ev.command,
            ruleName: ev.ruleName,
            description: ev.description,
            critical: ev.critical,
            isMultiline: ev.isMultiline,
            fullInput: ev.fullInput,
          },
        ]);
      } else if (ev.type === "aiAgentEvent" && ev.sessionId === sessionId) {
        aiHandlersRef.current.get(sessionId)?.(ev.event);
      } else if (ev.type === "krpAuthPending" && ev.notice.sessionId === sessionId) {
        setKrpAuthQueue((prev) => {
          if (
            prev.some(
              (n) => n.attemptId === ev.notice.attemptId && n.requestId === ev.notice.requestId
            )
          ) {
            return prev;
          }
          return [...prev, ev.notice];
        });
      } else if (ev.type === "krpHostKeyChanged" && ev.sessionId === sessionId) {
        setKrpHostKeyNotice(ev.notice);
      }
    });

    const unsubHk = appWin.listen<string>("deskhub://hotkey", (e) => {
      if (e.payload === "toggle-fullscreen") {
        toggleFullscreen();
      }
    });

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      if (e.key === "F11" && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) {
        e.preventDefault();
        toggleFullscreen();
      }
    };
    window.addEventListener("keydown", onKeyDown);

    return () => {
      cancelled = true;
      stopRdpStream?.();
      mql.removeEventListener("change", applyTheme);
      window.removeEventListener("keydown", onKeyDown);
      void unsubPromise.then((fn) => fn());
      void unsubHk.then((fn) => fn());
      void unsubResize.then((fn) => fn());
    };
  }, [appWin, protocol, sessionId, fetchKrpTicket, toggleFullscreen]);

  const activeHostKey = hostKeyQueue[0] ?? null;
  const activeRdpAuth = rdpAuthQueue[0] ?? null;
  const activeSshAuth = sshAuthQueue[0] ?? null;
  const activeDanger = dangerQueue[0] ?? null;

  return (
    <div className="w-screen h-screen flex flex-col ku-shell select-none overflow-hidden">
      {!fullscreen && (
        <div
          data-tauri-drag-region={!isWebBrowserMode() ? "" : undefined}
          onMouseDown={(e) => {
            if (
              !isWebBrowserMode() &&
              e.button === 0 &&
              e.detail === 1 &&
              (e.target as HTMLElement).closest("button, [data-titlebar-control]") == null
            ) {
              void appWin.startDragging();
            }
          }}
          onDoubleClick={(e) => {
            if (
              !isWebBrowserMode() &&
              (e.target as HTMLElement).closest("button, [data-titlebar-control]") == null
            ) {
              void appWin.toggleMaximize();
            }
          }}
          className="h-9 shrink-0 ku-titlebar relative z-40 flex items-center justify-between px-3 text-xs"
        >
          <div className="flex items-center gap-2 min-w-0">
            <ProtocolBadgeIcon protocol={protocol} size={14} />
            <span className="font-medium truncate">{tab.title}</span>
            <span className="px-1.5 py-0.5 rounded bg-zinc-800 text-[10px] text-zinc-400 uppercase">
              {isWebBrowserMode() ? "Web 独立标签" : "独立会话窗口"} · {protocol}
            </span>
          </div>
          <div className="flex items-center gap-1">
            <div
              ref={setTitlebarControlSlot}
              data-titlebar-control
              className="flex items-center shrink-0 mr-1"
            />
            <button
              onClick={toggleFullscreen}
              className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-zinc-100"
              title="沉浸全屏 (F11 / Ctrl+Alt+Shift+F)"
            >
              <Maximize2 size={13} />
            </button>
            {!isWebBrowserMode() ? (
              <>
                <button
                  onClick={() => void appWin.minimize()}
                  className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-zinc-100"
                  title="最小化到任务栏"
                >
                  <Minus size={13} />
                </button>
                <button
                  onClick={() => void appWin.toggleMaximize()}
                  className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-zinc-100"
                  title={isMaximized ? "还原窗口" : "最大化窗口"}
                >
                  <Square size={12} />
                </button>
                <button
                  onClick={() => void appWin.close()}
                  className="p-1.5 rounded hover:bg-rose-600 text-zinc-400 hover:text-white"
                  title="关闭独立窗口并断开会话"
                >
                  <X size={14} />
                </button>
              </>
            ) : (
              <button
                onClick={() => {
                  const cmd =
                    protocol === "rdp"
                      ? "disconnect_rdp"
                      : protocol === "ssh"
                      ? "disconnect_ssh"
                      : "disconnect_krp";
                  void invoke(cmd, { sessionId }).catch(() => {});
                  window.close();
                }}
                className="px-2 py-1 rounded hover:bg-rose-600 text-zinc-300 hover:text-white text-[11px] flex items-center gap-1"
                title="断开当前会话并关闭标签页"
              >
                <X size={12} /> 断开
              </button>
            )}
          </div>
        </div>
      )}

      <div className="flex-1 min-h-0 relative">
        {protocol === "rdp" && (
          <RdpWorkbench
            tab={tab}
            visible
            fullscreen={fullscreen}
            controlSlotEl={!fullscreen ? titlebarControlSlot : null}
            registerFrameHandler={registerFrameHandler}
            onReconnect={() => {
              void invoke("rdp_reconnect_now", { sessionId })
                .then(() => notify("正在原地重新连接远端 Windows..."))
                .catch((err) => notify(`重连失败：${String(err)}`));
            }}
            onTogglePauseReconnect={(paused) => {
              void invoke("rdp_set_reconnect_paused", { sessionId, paused }).catch(() => {});
              setTab((prev) => ({
                ...prev,
                reconnectPaused: paused,
                reconnectInfo: prev.reconnectInfo ? { ...prev.reconnectInfo, paused } : prev.reconnectInfo,
              }));
            }}
            onNotify={notify}
          />
        )}
        {protocol === "ssh" && (
          <SshWorkbench
            tab={tab}
            visible
            fullscreen={fullscreen}
            registerOutputHandler={registerOutputHandler}
            registerAgentHandler={registerAgentHandler}
            cwd={cwd}
            hostInfo={hostInfo}
            resourceHistory={resources}
            transfers={transfers}
            defaultSafetyMode={defaultSafetyMode}
            onReconnect={() => {
              void invoke("ssh_reconnect_now", { sessionId })
                .then(() => notify("正在重新连接 SSH..."))
                .catch((err) => notify(`SSH 重连失败：${String(err)}`));
            }}
            onNotify={notify}
          />
        )}
        {protocol === "krp" &&
          (tab.krpEndpoint ? (
            <KrpStageCanvas
              sessionId={sessionId}
              title={tab.title}
              sessionState={tab.state}
              statusMessage={tab.statusMessage}
              endpoint={tab.krpEndpoint}
              visible
              active
              fullscreen={fullscreen}
              controlSlotEl={!fullscreen ? titlebarControlSlot : null}
              onReconnect={serverId ? () => void reconnectDetachedKrp() : undefined}
              onDisconnect={() => void appWin.close()}
              onNotify={notify}
            />
          ) : ticketError ? (
            <div className="w-full h-full flex flex-col items-center justify-center gap-3 text-xs text-rose-400 p-6">
              <div>{ticketError}</div>
              <button
                onClick={() => fetchKrpTicket()}
                className="px-3.5 py-1.5 rounded-lg ku-primary-btn font-medium"
              >
                重试获取流票据
              </button>
            </div>
          ) : (
            <div className="w-full h-full flex items-center justify-center text-xs text-zinc-400">
              正在获取 KRP 热迁移流票据...
            </div>
          ))}
      </div>

      {/* 独立窗口全屏同样使用边缘自动隐藏悬浮栏，绝不遮挡远端应用右上角关闭按钮 */}
      <FullscreenOverlay
        active={fullscreen}
        tabs={[tab]}
        activeTabId={tab.id}
        position={fsPosition}
        triggerMode={fsTriggerMode}
        pinned={fsPinned}
        onTogglePin={() => {
          const next = !fsPinned;
          setFsPinned(next);
          void invoke("set_app_setting", { key: "ui.barPinned", value: next ? "1" : "0" }).catch(() => {});
        }}
        onChangePosition={(pos) => {
          setFsPosition(pos);
          void invoke("set_app_setting", { key: "ui.barPosition", value: pos }).catch(() => {});
        }}
        onSelectTab={() => {}}
        onExitFullscreen={toggleFullscreen}
        onNotify={notify}
      />

      {activeHostKey && (
        <HostKeyPromptModal
          prompt={activeHostKey}
          onResolve={(accept) => {
            void invoke("resolve_host_key", {
              promptId: activeHostKey.promptId,
              accept,
            }).catch(() => {});
            setHostKeyQueue((prev) => prev.slice(1));
          }}
        />
      )}

      {activeRdpAuth && (
        <RdpAuthPromptModal
          prompt={activeRdpAuth}
          onSubmit={({ username, domain, password, saveToServer }) => {
            const current = activeRdpAuth;
            setRdpAuthQueue((prev) => prev.slice(1));
            void invoke("resolve_rdp_auth", {
              promptId: current.promptId,
              accept: true,
              username,
              domain: domain || null,
              password,
              saveForServerId: saveToServer ? current.serverId ?? null : null,
            }).catch((err) => notify(`凭据处理异常：${String(err)}`));
          }}
          onCancel={() => {
            const current = activeRdpAuth;
            setRdpAuthQueue((prev) => prev.slice(1));
            void invoke("resolve_rdp_auth", {
              promptId: current.promptId,
              accept: false,
              username: null,
              domain: null,
              password: null,
              saveForServerId: null,
            }).catch(() => {});
          }}
        />
      )}

      {activeSshAuth && (
        <SshAuthPromptModal
          prompt={activeSshAuth}
          onSubmit={({ username, password, privateKeyPath, passphrase, saveToServer }) => {
            const current = activeSshAuth;
            setSshAuthQueue((prev) => prev.slice(1));
            void invoke("resolve_ssh_auth", {
              promptId: current.promptId,
              accept: true,
              username,
              password,
              privateKeyPath,
              passphrase,
              saveForServerId: saveToServer ? current.serverId ?? null : null,
            })
              .then(() => {
                if (saveToServer) notify("SSH 凭据已加密保存并绑定到此服务器");
              })
              .catch((err) => notify(`SSH 凭据处理异常：${String(err)}`));
          }}
          onCancel={() => {
            const current = activeSshAuth;
            setSshAuthQueue((prev) => prev.slice(1));
            void invoke("resolve_ssh_auth", {
              promptId: current.promptId,
              accept: false,
              username: null,
              password: null,
              privateKeyPath: null,
              passphrase: null,
              saveForServerId: null,
            }).catch(() => {});
          }}
        />
      )}

      {activeDanger && (
        <DangerCommandModal
          prompt={activeDanger}
          onResolve={(proceed) => {
            if (proceed) {
              const payload =
                activeDanger.isMultiline && activeDanger.fullInput
                  ? activeDanger.fullInput
                  : activeDanger.fullInput || "\r";
              void invoke("ssh_input", {
                sessionId: activeDanger.sessionId,
                text: payload,
                bypassDanger: true,
              }).catch(() => {});
            } else if (!activeDanger.isMultiline) {
              void invoke("ssh_input", {
                sessionId: activeDanger.sessionId,
                text: "\u0003",
                bypassDanger: true,
              }).catch(() => {});
            }
            setDangerQueue((prev) => prev.slice(1));
          }}
        />
      )}

      {krpAuthQueue[0] && (
        <KrpDynamicAuthModal
          notice={krpAuthQueue[0]}
          onClose={() => setKrpAuthQueue((prev) => prev.slice(1))}
        />
      )}

      {krpHostKeyNotice && (
        <KrpHostKeyChangedModal
          notice={krpHostKeyNotice}
          busy={krpRetrustBusy}
          onRetrust={async () => {
            const hostId = krpHostKeyNotice.hostId;
            setKrpRetrustBusy(true);
            try {
              await invoke("krp_retrust_host_key", { hostId });
              setKrpHostKeyNotice(null);
              notify(`已解除设备 ${hostId} 的旧公钥钉扎，正在重连...`);
              await reconnectDetachedKrp();
            } catch (err) {
              notify(`解除旧钉扎失败：${String(err)}`);
            } finally {
              setKrpRetrustBusy(false);
            }
          }}
          onCancel={() => setKrpHostKeyNotice(null)}
        />
      )}

      {toast && (
        <div className="fixed bottom-4 right-4 z-50 px-3.5 py-2 rounded-xl ku-popover text-xs">
          {toast}
        </div>
      )}
    </div>
  );
};

// =========================================================================
// 主桌面工作台外壳（单 WebView2 窄侧边图标条 + 融合标签标题栏 + 4 布局拖拽分屏 + 全能力集成）
// =========================================================================

export const App: React.FC = () => {
  const detachedParams = useMemo(() => parseDetachedParams(), []);
  if (detachedParams) {
    return (
      <DetachedSessionApp
        sessionId={detachedParams.sessionId}
        protocol={detachedParams.protocol}
        title={detachedParams.title}
        serverId={detachedParams.serverId}
        host={detachedParams.host}
        port={detachedParams.port}
        width={detachedParams.width}
        height={detachedParams.height}
        initialState={detachedParams.initialState}
        initialTheme={detachedParams.theme}
      />
    );
  }
  return <MainDesktopApp />;
};

const MainDesktopApp: React.FC = () => {
  const appWin = useMemo(() => getCurrentWindow(), []);

  // 运行时 & 目录 & 设置
  const [runtimeInfo, setRuntimeInfo] = useState<RuntimeInfo | null>(null);
  const [catalog, setCatalog] = useState<CatalogSnapshot | null>(null);
  const [appSettings, setAppSettings] = useState<Record<string, string>>({});
  const [vaultStatus, setVaultStatus] = useState<VaultStatus>("Unlocked");
  const [probes, setProbes] = useState<Record<string, PortProbeResult>>({});

  // 导航与视图
  const [drawerOpen, setDrawerOpen] = useState(true);
  const [view, setView] = useState<MainView>("workspace");
  const [layout, setLayout] = useState<LayoutMode>("single");
  const [colRatio, setColRatio] = useState(0.5);
  const [rowRatio, setRowRatio] = useState(0.5);
  const [isMaximized, setIsMaximized] = useState(false);
  const [titlebarControlSlot, setTitlebarControlSlot] = useState<HTMLDivElement | null>(null);

  // 会话标签与分屏槽位
  const [tabs, setTabs] = useState<SessionTab[]>([]);
  const [activeTabId, setActiveTabId] = useState<string | null>(null);
  const [paneOrder, setPaneOrder] = useState<string[]>([]);
  const [dragTabId, setDragTabId] = useState<string | null>(null);
  const [tabCtxMenu, setTabCtxMenu] = useState<TabContextMenu>(null);

  // SSH 运行态映射（按 sessionId 索引）
  const [sshCwds, setSshCwds] = useState<Record<string, string>>({});
  const [sshHostInfos, setSshHostInfos] = useState<Record<string, HostSystemInfo>>({});
  const [sshResources, setSshResources] = useState<Record<string, SshResourceFrame[]>>({});
  const [sftpTransfers, setSftpTransfers] = useState<Record<string, SftpTransferProgress[]>>({});

  // 全屏状态（红线 #28）
  const [fullscreen, setFullscreen] = useState(false);
  const [fsPinned, setFsPinned] = useState(false);
  const [fsPosition, setFsPosition] = useState<FullscreenBarPosition>("top");
  const [fsTriggerMode, setFsTriggerMode] = useState<FullscreenTriggerMode>("handle");

  // 弹窗状态
  const [serverModal, setServerModal] = useState<{ open: boolean; initial?: ServerItem | null; groupId?: string }>({
    open: false,
  });
  const [batchAddModal, setBatchAddModal] = useState<{ open: boolean; groupId?: string }>({ open: false });
  const [groupModal, setGroupModal] = useState<{ open: boolean; initial?: ServerGroup | null; parentId?: string }>({
    open: false,
  });
  const [credModalOpen, setCredModalOpen] = useState(false);
  const [relayModalOpen, setRelayModalOpen] = useState(false);
  const [gatewayModalOpen, setGatewayModalOpen] = useState(false);
  const [smartGroupModalOpen, setSmartGroupModalOpen] = useState(false);
  const [closeConfirmOpen, setCloseConfirmOpen] = useState(false);
  const [quickJumpOpen, setQuickJumpOpen] = useState(false);
  const [hostKeyQueue, setHostKeyQueue] = useState<HostKeyPromptState[]>([]);
  const [rdpAuthQueue, setRdpAuthQueue] = useState<RdpAuthPromptData[]>([]);
  const [sshAuthQueue, setSshAuthQueue] = useState<SshAuthPromptData[]>([]);
  const [dangerQueue, setDangerQueue] = useState<DangerPromptState[]>([]);
  const [krpAuthQueue, setKrpAuthQueue] = useState<KrpAuthPendingEvent[]>([]);
  const [krpHostKeyNotice, setKrpHostKeyNotice] = useState<{
    sessionId: string;
    notice: KrpHostKeyChangedNotice;
  } | null>(null);
  const [krpRetrustBusy, setKrpRetrustBusy] = useState(false);
  const [systemPrefersLight, setSystemPrefersLight] = useState(() =>
    typeof window !== "undefined"
      ? window.matchMedia("(prefers-color-scheme: light)").matches
      : false
  );

  // KuKu 风格 Bento 工作台首页快速发起状态
  const [homeProto, setHomeProto] = useState<"krp" | "rdp" | "ssh">("krp");
  const [homeTarget, setHomeTarget] = useState("");
  const [homeRelayId, setHomeRelayId] = useState("");
  const [homeConnecting, setHomeConnecting] = useState(false);
  const [homeLanPeers, setHomeLanPeers] = useState<KrpDiscoveredPeer[]>([]);
  const [homeScanningLan, setHomeScanningLan] = useState(false);

  // Toast 通知
  const [toast, setToast] = useState<string | null>(null);

  // 高频回调表（不触发全树重渲染）
  const rdpHandlersRef = useRef<Map<string, (rect: DecodedRdpDirtyRect) => void>>(new Map());
  const sshOutputHandlersRef = useRef<Map<string, (text: string) => void>>(new Map());
  const sshOutputBacklogRef = useRef<Map<string, string[]>>(new Map());
  const aiHandlersRef = useRef<Map<string, (ev: AgentEvent) => void>>(new Map());
  const pendingKrpRetriesRef = useRef<Map<string, () => Promise<void>>>(new Map());
  const pendingEarlyEventsRef = useRef<Map<string, AppEvent[]>>(new Map());
  const tabsRef = useRef<SessionTab[]>(tabs);
  tabsRef.current = tabs;
  const detachedSessionIdsRef = useRef<Set<string>>(new Set());
  const visibleSlotsRef = useRef<string[]>([]);
  const workspaceRef = useRef<HTMLDivElement>(null);
  const catalogRef = useRef<CatalogSnapshot | null>(null);
  catalogRef.current = catalog;
  const restoredOnceRef = useRef(false);
  const restoreCompletedRef = useRef(false);
  const consumedLaunchIntentRef = useRef(false);

  const notify = useCallback((msg: string) => {
    setToast(msg);
  }, []);

  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(() => setToast(null), 3400);
    return () => window.clearTimeout(t);
  }, [toast]);

  // 注册高频渲染回调
  const registerFrameHandler = useCallback(
    (sessionId: string, handler: (rect: DecodedRdpDirtyRect) => void) => {
      rdpHandlersRef.current.set(sessionId, handler);
      return () => {
        rdpHandlersRef.current.delete(sessionId);
      };
    },
    []
  );

  const registerOutputHandler = useCallback(
    (sessionId: string, handler: (text: string) => void) => {
      sshOutputHandlersRef.current.set(sessionId, handler);
      const pending = sshOutputBacklogRef.current.get(sessionId);
      if (pending && pending.length > 0) {
        for (const chunk of pending) handler(chunk);
        sshOutputBacklogRef.current.delete(sessionId);
      }
      return () => {
        sshOutputHandlersRef.current.delete(sessionId);
      };
    },
    []
  );

  const registerAgentHandler = useCallback((sessionId: string, handler: (ev: AgentEvent) => void) => {
    aiHandlersRef.current.set(sessionId, handler);
    return () => {
      aiHandlersRef.current.delete(sessionId);
    };
  }, []);

  // 加载/刷新数据
  const refreshAll = useCallback(async () => {
    try {
      const [info, snap, settings] = await Promise.all([
        invoke<RuntimeInfo>("get_runtime_info"),
        invoke<CatalogSnapshot>("get_catalog_snapshot"),
        invoke<Record<string, string>>("get_all_app_settings"),
      ]);
      setRuntimeInfo(info);
      setCatalog(snap);
      setVaultStatus(snap.vaultStatus);
      setAppSettings(settings);
      const pos = settings["ui.barPosition"];
      if (pos === "top" || pos === "left" || pos === "right") setFsPosition(pos);
      const trig = settings["ui.barTriggerMode"];
      if (trig === "handle" || trig === "hotspot") setFsTriggerMode(trig);
      setFsPinned(settings["ui.barPinned"] === "1" || settings["ui.barPinned"] === "true");
    } catch (err) {
      notify(`加载工作台数据失败：${String(err)}`);
    }
  }, [notify]);

  // 实时同步应用外观主题（system / light / dark）到根元素 data-theme
  useEffect(() => {
    const pref = appSettings["ui.themePreference"] ?? "dark";
    const mql = window.matchMedia("(prefers-color-scheme: light)");
    const apply = () => {
      setSystemPrefersLight(mql.matches);
      const effective = pref === "system" ? (mql.matches ? "light" : "dark") : pref;
      if (effective === "light") {
        document.documentElement.dataset.theme = "light";
      } else {
        delete document.documentElement.dataset.theme;
      }
    };
    apply();
    mql.addEventListener("change", apply);
    return () => mql.removeEventListener("change", apply);
  }, [appSettings["ui.themePreference"]]);

  const handleSettingChanged = useCallback(
    async (key: string, value: string) => {
      try {
        await invoke("set_app_setting", { key, value });
        setAppSettings((prev) => ({ ...prev, [key]: value }));
        if (key === "ui.barPosition" && (value === "top" || value === "left" || value === "right")) {
          setFsPosition(value);
        }
        if (key === "ui.barTriggerMode" && (value === "handle" || value === "hotspot")) {
          setFsTriggerMode(value);
        }
        if (key === "ui.barPinned") {
          setFsPinned(value === "1" || value === "true");
        }
      } catch (err) {
        notify(`保存设置失败：${String(err)}`);
      }
    },
    [notify]
  );

  // 打开会话标签辅助（同步更新 tabsRef 并立即回放在标签挂载前先到达的早到事件，彻底消除快连竞态丢事件）
  const openOrFocusTab = useCallback((tab: SessionTab) => {
    const early = pendingEarlyEventsRef.current.get(tab.id);
    pendingEarlyEventsRef.current.delete(tab.id);
    let mergedTab: SessionTab = { ...tab };
    let earlyCwd: string | null = null;
    let earlyHostInfo: HostSystemInfo | null = null;
    const earlyRes: SshResourceFrame[] = [];
    if (early && early.length > 0) {
      for (const ev of early) {
        if (ev.type === "sessionStateChanged") {
          mergedTab = {
            ...mergedTab,
            state: ev.state,
            statusMessage: ev.message ?? ev.disconnectLabel ?? null,
            reconnectInfo: null,
          };
        } else if (ev.type === "rdpReconnectScheduled") {
          mergedTab = {
            ...mergedTab,
            state: "Reconnecting",
            reconnectInfo: {
              attempt: ev.attempt,
              maxAttempts: ev.maxAttempts,
              delaySecs: ev.delaySecs,
              paused: mergedTab.reconnectPaused ?? false,
            },
          };
        } else if (ev.type === "rdpDesktopResized") {
          mergedTab = { ...mergedTab, desktopWidth: ev.width, desktopHeight: ev.height };
        } else if (ev.type === "sshCwdChanged") {
          earlyCwd = ev.cwd;
        } else if (ev.type === "sshHostInfo") {
          earlyHostInfo = ev.info;
        } else if (ev.type === "sshResourceFrame") {
          earlyRes.push(ev.frame);
        }
      }
    }
    setTabs((prev) => {
      const idx = prev.findIndex((t) => t.id === mergedTab.id);
      const next =
        idx >= 0
          ? prev.map((t, i) => (i === idx ? { ...t, ...mergedTab } : t))
          : [...prev, mergedTab];
      tabsRef.current = next;
      return next;
    });
    if (!tabsRef.current.some((t) => t.id === mergedTab.id)) {
      tabsRef.current = [...tabsRef.current, mergedTab];
    }
    if (earlyCwd !== null) {
      setSshCwds((prev) => ({ ...prev, [mergedTab.id]: earlyCwd! }));
    }
    if (earlyHostInfo !== null) {
      setSshHostInfos((prev) => ({ ...prev, [mergedTab.id]: earlyHostInfo! }));
    }
    if (earlyRes.length > 0) {
      setSshResources((prev) => ({
        ...prev,
        [mergedTab.id]: [...(prev[mergedTab.id] ?? []), ...earlyRes].slice(-30),
      }));
    }
    setActiveTabId(mergedTab.id);
    setPaneOrder((prev) => [mergedTab.id, ...prev.filter((id) => id !== mergedTab.id)]);
    setView("workspace");
  }, []);

  // 统一连接资产服务器（RDP / SSH / KRP）
  const connectServer = useCallback(
    async (srv: ServerItem) => {
      const proto = effectiveProtocol(srv);
      const colorTag = parseColorTag(srv.settingsJson);
      try {
        if (proto === "krp") {
          const sessionId = crypto.randomUUID();
          pendingKrpRetriesRef.current.set(sessionId, () => connectServer(srv));
          try {
            const ep = await invoke<KrpFrameWsEndpoint>("krp_connect_server", {
              serverId: srv.id,
              sessionId,
            });
            pendingKrpRetriesRef.current.delete(sessionId);
            setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
            openOrFocusTab({
              id: sessionId,
              serverId: srv.id,
              protocol: "krp",
              title: srv.name,
              host: srv.host,
              port: srv.port,
              state: "Connected",
              colorTag,
              desktopWidth: 1280,
              desktopHeight: 720,
              krpEndpoint: ep,
            });
          } catch (err) {
            setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
            notify(`连接「${srv.name}」失败：${String(err)}`);
          }
          return;
        }

        const desc = await invoke<ConnectedSessionDescriptor>("connect_server", {
          serverId: srv.id,
          width: 1366,
          height: 820,
          cols: 110,
          rows: 34,
        });
        openOrFocusTab({
          id: desc.sessionId,
          serverId: desc.serverId ?? srv.id,
          protocol: desc.protocol,
          title: desc.title,
          host: desc.host,
          port: desc.port,
          state: "Connecting",
          colorTag: desc.colorTag ?? colorTag,
          desktopWidth: 1366,
          desktopHeight: 820,
        });
      } catch (err) {
        notify(`连接「${srv.name}」失败：${String(err)}`);
      }
    },
    [openOrFocusTab, notify]
  );

  // 分组一键批量连接（受并发限流）
  const batchConnectGroup = useCallback(
    async (serverIds: string[]) => {
      if (serverIds.length === 0) return;
      notify(`正在并发连接 ${serverIds.length} 台服务器...`);
      const map = new Map((catalogRef.current?.servers ?? []).map((s) => [s.id, s]));
      const nonKrpIds: string[] = [];
      const krpServers: ServerItem[] = [];
      for (const id of serverIds) {
        const srv = map.get(id);
        if (!srv) continue;
        if (effectiveProtocol(srv) === "krp") krpServers.push(srv);
        else nonKrpIds.push(id);
      }

      if (nonKrpIds.length > 0) {
        try {
          const conc = Math.max(
            1,
            Math.min(20, Number(appSettingsRef.current["ui.batchConnectConcurrency"] ?? "5") || 5)
          );
          const results = await invoke<Array<{ Ok?: ConnectedSessionDescriptor; Err?: string }>>(
            "batch_connect_servers",
            { serverIds: nonKrpIds, concurrency: conc, width: 1280, height: 760 }
          );
          let okCount = 0;
          let failCount = 0;
          for (const item of results) {
            if (item && "Ok" in item && item.Ok) {
              const d = item.Ok;
              okCount++;
              openOrFocusTab({
                id: d.sessionId,
                serverId: d.serverId,
                protocol: d.protocol,
                title: d.title,
                host: d.host,
                port: d.port,
                state: "Connecting",
                colorTag: d.colorTag,
                desktopWidth: 1280,
                desktopHeight: 760,
              });
            } else {
              failCount++;
            }
          }
          notify(`批量连接完成：成功 ${okCount} 台${failCount > 0 ? `，失败 ${failCount} 台` : ""}`);
        } catch (err) {
          notify(`批量连接失败：${String(err)}`);
        }
      }

      for (const srv of krpServers) {
        await connectServer(srv);
      }
    },
    [connectServer, openOrFocusTab, notify]
  );

  // 快速直连（RDP / SSH / KRP），返回 true 表示已成功发起
  const handleQuickConnect = useCallback(
    async (
      protocol: "rdp" | "ssh" | "krp",
      target: string,
      overrideRelayId?: string | null
    ): Promise<boolean> => {
      const cleaned = target.trim();
      if (!cleaned) return false;
      try {
        if (protocol === "rdp") {
          const parsed = parseQuickTarget(cleaned, 3389);
          if (!parsed) {
            notify("请输入有效的目标主机与端口（如 192.168.1.20:3389）");
            return false;
          }
          const sessionId = await invoke<string>("start_rdp_session", {
            args: {
              sessionId: null,
              title: parsed.host,
              host: parsed.host,
              port: parsed.port,
              username: parsed.user ?? null,
              domain: null,
              password: null,
              width: 1366,
              height: 820,
              gatewayHostname: null,
              gatewayPort: null,
            },
          });
          openOrFocusTab({
            id: sessionId,
            protocol: "rdp",
            title: parsed.host,
            host: parsed.host,
            port: parsed.port,
            state: "Connecting",
            desktopWidth: 1366,
            desktopHeight: 820,
          });
          return true;
        } else if (protocol === "ssh") {
          const parsed = parseQuickTarget(cleaned, 22);
          if (!parsed) {
            notify("请输入有效的 SSH 目标（如 root@10.0.0.8:22）");
            return false;
          }
          const sessionId = await invoke<string>("start_ssh_session", {
            args: {
              sessionId: null,
              title: parsed.host,
              host: parsed.host,
              port: parsed.port,
              username: parsed.user || "root",
              password: null,
              privateKeyPath: null,
              passphrase: null,
              cols: 110,
              rows: 34,
            },
          });
          openOrFocusTab({
            id: sessionId,
            protocol: "ssh",
            title: `${parsed.user || "root"}@${parsed.host}`,
            host: parsed.host,
            port: parsed.port,
            state: "Connecting",
            desktopWidth: 1280,
            desktopHeight: 720,
          });
          return true;
        } else {
          const digitsOnly = cleaned.replace(/[\s-]+/g, "");
          const isNineDigits = /^\d{9}$/.test(digitsOnly);
          const parsed = isNineDigits ? null : parseQuickTarget(cleaned, 17582);
          if (!isNineDigits && !parsed) {
            notify("请输入有效的局域网 IP[:17582] 或 9 位 KuKu 设备码");
            return false;
          }
          const chosenRelayId = isNineDigits
            ? overrideRelayId || catalogRef.current?.relays[0]?.id || null
            : null;
          if (isNineDigits && !chosenRelayId) {
            notify("使用 9 位设备码穿透连接需先配置至少一个自建 kuku-relay 中继节点");
            setRelayModalOpen(true);
            return false;
          }
          const sessionId = crypto.randomUUID();
          pendingKrpRetriesRef.current.set(sessionId, async () => {
            await handleQuickConnect("krp", cleaned, overrideRelayId);
          });
          const formattedDirect = parsed
            ? parsed.host.includes(":")
              ? `[${parsed.host}]:${parsed.port}`
              : `${parsed.host}:${parsed.port}`
            : null;
          const quickParams: KrpQuickConnectParams = {
            mode: isNineDigits ? "self_hosted_relay" : "lan_direct",
            directAddr: formattedDirect,
            host: parsed ? parsed.host : null,
            port: parsed ? parsed.port : null,
            peerCode: isNineDigits ? digitsOnly : null,
            relayId: chosenRelayId,
            password: null,
            targetFps: 60,
            enableAudio: true,
            preferYuv444: false,
          };
          try {
            const ep = await invoke<KrpFrameWsEndpoint>("krp_quick_connect", {
              req: {
                sessionId,
                ...quickParams,
              },
            });
            pendingKrpRetriesRef.current.delete(sessionId);
            setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
            openOrFocusTab({
              id: sessionId,
              protocol: "krp",
              title: ep.hostName || (isNineDigits ? `KRP ${digitsOnly}` : cleaned),
              host: parsed ? parsed.host : digitsOnly,
              port: parsed ? parsed.port : 17582,
              state: "Connected",
              desktopWidth: 1280,
              desktopHeight: 720,
              krpEndpoint: ep,
              krpQuickParams: quickParams,
            });
            return true;
          } catch (err) {
            setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
            throw err;
          }
        }
      } catch (err) {
        notify(`快速连接失败：${String(err)}`);
        return false;
      }
    },
    [openOrFocusTab, notify]
  );

  // 连接局域网扫描到的 KuKu 被控端
  const connectDiscoveredKrp = useCallback(
    async (peer: KrpDiscoveredPeer) => {
      const sessionId = crypto.randomUUID();
      pendingKrpRetriesRef.current.set(sessionId, () => connectDiscoveredKrp(peer));
      try {
        const parsed = parseHostPort(peer.addr, peer.krpPort || 17582);
        const bareHost = parsed?.host ?? peer.addr;
        const port = parsed?.port ?? (peer.krpPort || 17582);
        const directAddr = bareHost.includes(":") ? `[${bareHost}]:${port}` : `${bareHost}:${port}`;
        const quickParams: KrpQuickConnectParams = {
          mode: "lan_direct",
          directAddr,
          host: bareHost,
          port,
          peerCode: null,
          relayId: null,
          password: null,
          targetFps: 60,
          enableAudio: true,
          preferYuv444: false,
        };
        const ep = await invoke<KrpFrameWsEndpoint>("krp_quick_connect", {
          req: {
            sessionId,
            ...quickParams,
          },
        });
        pendingKrpRetriesRef.current.delete(sessionId);
        setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
        openOrFocusTab({
          id: sessionId,
          protocol: "krp",
          title: peer.hostName || bareHost,
          host: bareHost,
          port,
          state: "Connected",
          desktopWidth: 1280,
          desktopHeight: 720,
          krpEndpoint: ep,
          krpQuickParams: quickParams,
        });
      } catch (err) {
        setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== sessionId));
        notify(`直连局域网设备「${peer.hostName}」失败：${String(err)}`);
      }
    },
    [openOrFocusTab, notify]
  );

  // 将局域网发现的 KuKu 设备预填进新增服务器弹窗
  const saveDiscoveredKrp = useCallback((peer: KrpDiscoveredPeer) => {
    const parsed = parseHostPort(peer.addr, peer.krpPort || 17582);
    const parsedHost = parsed?.host ?? peer.addr.trim();
    const parsedPort = parsed?.port ?? (peer.krpPort || 17582);
    const now = new Date().toISOString();
    setServerModal({
      open: true,
      initial: {
        id: "",
        groupId: catalogRef.current?.groups[0]?.id ?? "",
        name: peer.hostName || parsedHost,
        host: parsedHost,
        port: parsedPort,
        osType: peer.platform.toLowerCase().includes("linux") ? "Linux" : "Windows",
        protocol: "Krp",
        notes: `通过局域网 UDP 17588 发现 (${peer.platform})`,
        tagsJson: null,
        credentialProfileId: null,
        gatewayProfileId: null,
        settingsJson: JSON.stringify({
          krp: {
            connectionMode: "lan_direct",
            peerId: null,
            relayId: null,
            targetFps: 60,
            enableAudio: true,
            preferYuv444: false,
          },
        }),
        sortOrder: 0,
        createdAt: now,
        updatedAt: now,
      },
    });
  }, []);

  const cleanupSessionUiMaps = useCallback((tabId: string) => {
    sshOutputBacklogRef.current.delete(tabId);
    pendingKrpRetriesRef.current.delete(tabId);
    pendingEarlyEventsRef.current.delete(tabId);
    setSshCwds((prev) => {
      if (!(tabId in prev)) return prev;
      const next = { ...prev };
      delete next[tabId];
      return next;
    });
    setSshHostInfos((prev) => {
      if (!(tabId in prev)) return prev;
      const next = { ...prev };
      delete next[tabId];
      return next;
    });
    setSshResources((prev) => {
      if (!(tabId in prev)) return prev;
      const next = { ...prev };
      delete next[tabId];
      return next;
    });
    setSftpTransfers((prev) => {
      if (!(tabId in prev)) return prev;
      const next = { ...prev };
      delete next[tabId];
      return next;
    });
  }, []);

  // 原子批量关闭多个会话标签（规避 forEach(closeTab) 因共享过期 tabsRef 导致 activeTabId 指向已死标签）
  const closeTabs = useCallback(
    (tabIds: string[]) => {
      if (tabIds.length === 0) return;
      const idSet = new Set(tabIds);
      for (const target of tabsRef.current) {
        if (!idSet.has(target.id)) continue;
        if (target.protocol === "rdp") void invoke("disconnect_rdp", { sessionId: target.id }).catch(() => {});
        else if (target.protocol === "ssh") void invoke("disconnect_ssh", { sessionId: target.id }).catch(() => {});
        else void invoke("disconnect_krp", { sessionId: target.id }).catch(() => {});
      }
      const nextTabs = tabsRef.current.filter((t) => !idSet.has(t.id));
      tabsRef.current = nextTabs;
      setTabs(nextTabs);
      setActiveTabId((cur) => (cur && idSet.has(cur) ? nextTabs[nextTabs.length - 1]?.id ?? null : cur));
      setPaneOrder((prev) => prev.filter((id) => !idSet.has(id)));
      setRdpAuthQueue((prev) => prev.filter((p) => !idSet.has(p.sessionId)));
      setSshAuthQueue((prev) => prev.filter((p) => !idSet.has(p.sessionId)));
      setDangerQueue((prev) => prev.filter((p) => !idSet.has(p.sessionId)));
      for (const tid of idSet) {
        cleanupSessionUiMaps(tid);
      }
    },
    [cleanupSessionUiMaps]
  );

  // 关闭单个会话标签（并断开底层协议会话，严格保持 state updater 纯净）
  const closeTab = useCallback(
    (tabId: string) => {
      closeTabs([tabId]);
    },
    [closeTabs]
  );

  // 拆出到独立窗口（不断线热迁移）
  const detachTab = useCallback(
    async (tab: SessionTab) => {
      detachedSessionIdsRef.current.add(tab.id);
      try {
        await invoke("detach_session_window", {
          sessionId: tab.id,
          protocol: tab.protocol,
          title: tab.title,
          serverId: tab.serverId ?? null,
          host: tab.host || null,
          port: tab.port || null,
          width: tab.desktopWidth || null,
          height: tab.desktopHeight || null,
          initialState: tab.state,
        });
        // 从主窗口移除标签，但**绝对不**断开后端会话！
        const nextTabs = tabsRef.current.filter((t) => t.id !== tab.id);
        tabsRef.current = nextTabs;
        setTabs(nextTabs);
        setActiveTabId((cur) => (cur === tab.id ? nextTabs[nextTabs.length - 1]?.id ?? null : cur));
        setPaneOrder((prev) => prev.filter((id) => id !== tab.id));
        setRdpAuthQueue((prev) => prev.filter((p) => p.sessionId !== tab.id));
        setSshAuthQueue((prev) => prev.filter((p) => p.sessionId !== tab.id));
        setDangerQueue((prev) => prev.filter((p) => p.sessionId !== tab.id));
        cleanupSessionUiMaps(tab.id);
        notify(`已将会话「${tab.title}」拆出到独立窗口（不断线）`);
      } catch (err) {
        detachedSessionIdsRef.current.delete(tab.id);
        notify(`拆出独立窗口失败：${String(err)}`);
      }
    },
    [cleanupSessionUiMaps, notify]
  );

  // 重连某个标签（RDP/SSH 优先原地重连保留标签槽位与交互凭据，若底层会话已释放再回落资产重连）
  const reconnectTab = useCallback(
    async (tab: SessionTab) => {
      if (tab.protocol === "rdp") {
        try {
          await invoke("rdp_reconnect_now", { sessionId: tab.id });
          notify(`正在重新连接「${tab.title}」...`);
          return;
        } catch (err) {
          if (tab.serverId) {
            const srv = catalogRef.current?.servers.find((s) => s.id === tab.serverId);
            if (srv) {
              closeTab(tab.id);
              await connectServer(srv);
              return;
            }
          }
          notify(`重新连接「${tab.title}」失败：${String(err)}`);
          return;
        }
      }
      if (tab.protocol === "ssh") {
        try {
          await invoke("ssh_reconnect_now", { sessionId: tab.id });
          notify(`正在重新连接「${tab.title}」...`);
          return;
        } catch (err) {
          if (tab.serverId) {
            const srv = catalogRef.current?.servers.find((s) => s.id === tab.serverId);
            if (srv) {
              closeTab(tab.id);
              await connectServer(srv);
              return;
            }
          }
          notify(`重新连接「${tab.title}」失败：${String(err)}`);
          return;
        }
      }
      if (tab.serverId) {
        const srv = catalogRef.current?.servers.find((s) => s.id === tab.serverId);
        if (srv) {
          closeTab(tab.id);
          await connectServer(srv);
          return;
        }
      }
      if (tab.protocol === "krp" && tab.krpQuickParams) {
        const params = tab.krpQuickParams;
        const tabSnapshot = { ...tab };
        closeTab(tab.id);
        const newSessionId = crypto.randomUUID();
        pendingKrpRetriesRef.current.set(newSessionId, () => reconnectTab(tabSnapshot));
        try {
          const ep = await invoke<KrpFrameWsEndpoint>("krp_quick_connect", {
            req: {
              sessionId: newSessionId,
              ...params,
            },
          });
          pendingKrpRetriesRef.current.delete(newSessionId);
          setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== newSessionId));
          openOrFocusTab({
            id: newSessionId,
            protocol: "krp",
            title: ep.hostName || tab.title,
            host: tab.host,
            port: tab.port,
            state: "Connected",
            desktopWidth: 1280,
            desktopHeight: 720,
            krpEndpoint: ep,
            krpQuickParams: params,
          });
          notify(`已重新连接「${tab.title}」`);
        } catch (err) {
          setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== newSessionId));
          notify(`重新连接「${tab.title}」失败：${String(err)}`);
        }
        return;
      }
      notify("快速直连会话请重新在左侧或工作台首页输入地址发起连接");
    },
    [closeTab, connectServer, openOrFocusTab, notify]
  );

  const handleRetrustKrpHostKey = useCallback(async () => {
    if (!krpHostKeyNotice) return;
    const { sessionId: failedSid, notice } = krpHostKeyNotice;
    const hostId = notice.hostId;
    setKrpRetrustBusy(true);
    try {
      await invoke("krp_retrust_host_key", { hostId });
      setKrpHostKeyNotice(null);
      notify(`已解除设备 ${hostId} 的旧公钥钉扎，正在重新连接...`);
      const retry = pendingKrpRetriesRef.current.get(failedSid);
      pendingKrpRetriesRef.current.delete(failedSid);
      if (retry) {
        await retry();
      }
    } catch (err) {
      notify(`解除旧钉扎失败：${String(err)}`);
    } finally {
      setKrpRetrustBusy(false);
    }
  }, [krpHostKeyNotice, notify]);

  const handleHomeScanLan = useCallback(async () => {
    setHomeScanningLan(true);
    try {
      const peers = await invoke<KrpDiscoveredPeer[]>("krp_scan_lan", { timeoutMs: 1400 });
      setHomeLanPeers(peers);
      if (peers.length === 0) {
        notify("局域网 UDP 17588 暂未发现广播中的 KuKu 被控端");
      }
    } catch (err) {
      notify(`局域网扫描失败：${String(err)}`);
    } finally {
      setHomeScanningLan(false);
    }
  }, [notify]);

  // 切换沉浸全屏（红线 #28：支持 §4.4 `ui.fullscreenMonitor` 指定目标显示器）
  const appSettingsRef = useRef(appSettings);
  appSettingsRef.current = appSettings;

  const toggleFullscreen = useCallback(() => {
    setFullscreen((cur) => {
      const next = !cur;
      const monRaw = appSettingsRef.current["ui.fullscreenMonitor"];
      const parsedMon = monRaw && monRaw !== "auto" ? Number(monRaw) : NaN;
      const monitorIndex = Number.isInteger(parsedMon) && parsedMon >= 0 ? parsedMon : null;
      void invoke("set_immersive_fullscreen", { enabled: next, monitorIndex }).catch((err) =>
        notify(`切换全屏失败：${String(err)}`)
      );
      return next;
    });
  }, [notify]);

  // 初始启动加载 + 注册二进制 RDP 通道 + 恢复分屏比例 + 全局事件订阅
  useEffect(() => {
    void refreshAll();
    void invoke<string | null>("get_ui_state", { key: "split.colRatio" })
      .then((v) => {
        const n = v ? Number(v) : NaN;
        if (!Number.isNaN(n) && n >= 0.15 && n <= 0.85) setColRatio(n);
      })
      .catch(() => {});
    void invoke<string | null>("get_ui_state", { key: "split.rowRatio" })
      .then((v) => {
        const n = v ? Number(v) : NaN;
        if (!Number.isNaN(n) && n >= 0.15 && n <= 0.85) setRowRatio(n);
      })
      .catch(() => {});
    void invoke<string | null>("get_ui_state", { key: "split.layout" })
      .then((v) => {
        if (v === "single" || v === "twoCols" || v === "twoRows" || v === "quad") setLayout(v);
      })
      .catch(() => {});

    // 绑定桌面端本地高速二进制 RDP WebSocket（绕过 Tauri Channel fetch 往返）+ Channel 兜底
    const stopDesktopRdpStream = startDesktopRdpStream((sid, rect) => {
      rdpHandlersRef.current.get(sid)?.(rect);
    });
    const rdpCh = new Channel<ArrayBuffer>();
    rdpCh.onmessage = (raw) => {
      const decoded = decodeBinaryRdpPacket(raw);
      if (!decoded) return;
      rdpHandlersRef.current.get(decoded.sessionId)?.(decoded.rect);
    };
    void invoke("register_rdp_frame_channel", { channel: rdpCh }).catch(() => {});

    const bufferEarly = (sid: string, ev: AppEvent) => {
      if (detachedSessionIdsRef.current.has(sid)) return;
      const list = pendingEarlyEventsRef.current.get(sid) ?? [];
      list.push(ev);
      if (list.length > 32) list.shift();
      pendingEarlyEventsRef.current.set(sid, list);
    };

    const unsubEvent = listen<AppEvent>("deskhub://event", (e) => {
      const ev = e.payload;
      switch (ev.type) {
        case "catalogChanged":
          void refreshAll();
          break;
        case "settingsChanged":
          setAppSettings((prev) => ({ ...prev, [ev.key]: ev.value }));
          if (ev.key === "ui.barPosition" && (ev.value === "top" || ev.value === "left" || ev.value === "right")) {
            setFsPosition(ev.value);
          } else if (ev.key === "ui.barTriggerMode" && (ev.value === "handle" || ev.value === "hotspot")) {
            setFsTriggerMode(ev.value);
          } else if (ev.key === "ui.barPinned") {
            setFsPinned(ev.value === "1" || ev.value === "true");
          }
          break;
        case "vaultStatusChanged":
          setVaultStatus(ev.status);
          void refreshAll();
          break;
        case "launchIntentReceived": {
          const target = ev.intent.target?.trim();
          if (!target) break;
          const servers = catalogRef.current?.servers ?? [];
          const found = servers.find(
            (s) =>
              s.id.toLowerCase() === target.toLowerCase() ||
              s.name.toLowerCase() === target.toLowerCase() ||
              s.host.toLowerCase() === target.toLowerCase()
          );
          if (found) {
            if (ev.intent.action === "connect") {
              void connectServer(found);
            } else {
              setDrawerOpen(true);
              notify(`已定位到服务器：${found.name}`);
            }
          } else if (ev.intent.action === "connect") {
            void handleQuickConnect("rdp", target);
          }
          break;
        }
        case "sessionStateChanged":
          if (
            ev.protocol === "krp" &&
            (ev.state === "Connected" || ev.state === "Failed" || ev.state === "Disconnected")
          ) {
            setKrpAuthQueue((prev) => prev.filter((item) => item.sessionId !== ev.sessionId));
          }
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setTabs((prev) =>
            prev.map((t) =>
              t.id === ev.sessionId
                ? {
                    ...t,
                    state: ev.state,
                    statusMessage: ev.message ?? ev.disconnectLabel ?? null,
                    reconnectInfo: null,
                  }
                : t
            )
          );
          break;
        case "rdpReconnectScheduled":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setTabs((prev) =>
            prev.map((t) =>
              t.id === ev.sessionId
                ? {
                    ...t,
                    state: "Reconnecting",
                    reconnectInfo: {
                      attempt: ev.attempt,
                      maxAttempts: ev.maxAttempts,
                      delaySecs: ev.delaySecs,
                      paused: t.reconnectPaused ?? false,
                    },
                  }
                : t
            )
          );
          break;
        case "rdpDesktopResized":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setTabs((prev) =>
            prev.map((t) =>
              t.id === ev.sessionId ? { ...t, desktopWidth: ev.width, desktopHeight: ev.height } : t
            )
          );
          break;
        case "rdpAuthPrompt":
          if (detachedSessionIdsRef.current.has(ev.sessionId)) break;
          setRdpAuthQueue((prev) =>
            prev.some((p) => p.promptId === ev.promptId)
              ? prev
              : [
                  ...prev,
                  {
                    sessionId: ev.sessionId,
                    promptId: ev.promptId,
                    serverId: ev.serverId,
                    title: ev.title,
                    host: ev.host,
                    port: ev.port,
                    username: ev.username,
                    domain: ev.domain,
                    isGateway: ev.isGateway,
                  },
                ]
          );
          break;
        case "sshAuthPrompt":
          if (detachedSessionIdsRef.current.has(ev.sessionId)) break;
          setSshAuthQueue((prev) =>
            prev.some((p) => p.promptId === ev.promptId)
              ? prev
              : [
                  ...prev,
                  {
                    sessionId: ev.sessionId,
                    promptId: ev.promptId,
                    serverId: ev.serverId,
                    title: ev.title,
                    host: ev.host,
                    port: ev.port,
                    username: ev.username,
                  },
                ]
          );
          break;
        case "sshOutput": {
          if (detachedSessionIdsRef.current.has(ev.sessionId)) break;
          const handler = sshOutputHandlersRef.current.get(ev.sessionId);
          if (handler) {
            handler(ev.dataUtf8Lossy);
          } else {
            const list = sshOutputBacklogRef.current.get(ev.sessionId) ?? [];
            list.push(ev.dataUtf8Lossy);
            if (list.length > 200) list.shift();
            sshOutputBacklogRef.current.set(ev.sessionId, list);
          }
          break;
        }
        case "sshCwdChanged":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setSshCwds((prev) => ({ ...prev, [ev.sessionId]: ev.cwd }));
          break;
        case "sshHostInfo":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setSshHostInfos((prev) => ({ ...prev, [ev.sessionId]: ev.info }));
          break;
        case "sshResourceFrame":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) {
            bufferEarly(ev.sessionId, ev);
            break;
          }
          setSshResources((prev) => ({
            ...prev,
            [ev.sessionId]: [...(prev[ev.sessionId] ?? []).slice(-29), ev.frame],
          }));
          break;
        case "sshHostKeyPrompt":
          if (detachedSessionIdsRef.current.has(ev.sessionId)) break;
          setHostKeyQueue((prev) =>
            prev.some((p) => p.promptId === ev.promptId)
              ? prev
              : [
                  ...prev,
                  {
                    promptId: ev.promptId,
                    info: ev.info,
                    isChanged: ev.isChanged,
                    previousFingerprint: ev.previousFingerprint,
                  },
                ]
          );
          break;
        case "sftpTransferProgress":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) break;
          setSftpTransfers((prev) => {
            const cur = prev[ev.sessionId] ?? [];
            const others = cur.filter((x) => x.transferId !== ev.progress.transferId);
            return { ...prev, [ev.sessionId]: [ev.progress, ...others].slice(0, 12) };
          });
          break;
        case "dangerCommandBlocked":
          if (!tabsRef.current.some((t) => t.id === ev.sessionId)) break;
          setDangerQueue((prev) => [
            ...prev,
            {
              sessionId: ev.sessionId,
              command: ev.command,
              ruleName: ev.ruleName,
              description: ev.description,
              critical: ev.critical,
              isMultiline: ev.isMultiline,
              fullInput: ev.fullInput,
            },
          ]);
          break;
        case "aiAgentEvent":
          aiHandlersRef.current.get(ev.sessionId)?.(ev.event);
          break;
        case "krpAuthPending":
          if (ev.notice.sessionId && detachedSessionIdsRef.current.has(ev.notice.sessionId)) break;
          setKrpAuthQueue((prev) => {
            if (prev.some((n) => n.attemptId === ev.notice.attemptId && n.requestId === ev.notice.requestId)) {
              return prev;
            }
            return [...prev, ev.notice];
          });
          break;
        case "krpHostKeyChanged":
          if (detachedSessionIdsRef.current.has(ev.sessionId)) break;
          setKrpHostKeyNotice({ sessionId: ev.sessionId, notice: ev.notice });
          break;
      }
    });

    const unsubClose = appWin.listen("deskhub://close-requested", () => {
      setCloseConfirmOpen(true);
    });

    const unsubHotkey = appWin.listen<string>("deskhub://hotkey", (e) => {
      if (e.payload === "toggle-fullscreen") {
        toggleFullscreen();
      }
    });

    const unsubResize = appWin.onResized(async () => {
      try {
        setIsMaximized(await appWin.isMaximized());
      } catch {
        // ignore
      }
    });

    // 阻止 WebView2 默认拖拽导航行为，确保 HTML5 标签重排与拖出独立窗正常触发
    const preventDragNav = (ev: DragEvent) => {
      if (ev.dataTransfer?.types?.includes("Files")) {
        ev.preventDefault();
      }
    };
    window.addEventListener("dragover", preventDragNav);
    window.addEventListener("drop", preventDragNav);

    return () => {
      stopDesktopRdpStream();
      window.removeEventListener("dragover", preventDragNav);
      window.removeEventListener("drop", preventDragNav);
      void unsubEvent.then((fn) => fn());
      void unsubClose.then((fn) => fn());
      void unsubHotkey.then((fn) => fn());
      void unsubResize.then((fn) => fn());
    };
  }, [appWin, refreshAll, connectServer, handleQuickConnect, toggleFullscreen, notify]);

  // 启动后目录就绪且凭据库已解锁时：拉取首启 CLI / deskhub:// 深链意图（零 800ms 竞态丢失）
  useEffect(() => {
    if (consumedLaunchIntentRef.current || !catalog || vaultStatus === "Locked") return;
    consumedLaunchIntentRef.current = true;
    void invoke<{ action: string; target?: string } | null>("take_pending_launch_intent")
      .then((intent) => {
        const target = intent?.target?.trim();
        if (!intent || !target) return;
        const found = catalog.servers.find(
          (s) =>
            s.id.toLowerCase() === target.toLowerCase() ||
            s.name.toLowerCase() === target.toLowerCase() ||
            s.host.toLowerCase() === target.toLowerCase()
        );
        if (found) {
          if (intent.action === "connect") {
            void connectServer(found);
          } else {
            setDrawerOpen(true);
            notify(`已定位到服务器：${found.name}`);
          }
        } else if (intent.action === "connect") {
          void handleQuickConnect("rdp", target);
        }
      })
      .catch(() => {});
  }, [catalog, vaultStatus, connectServer, handleQuickConnect, notify]);

  // 可选：启动时恢复上次打开的会话标签（必须在恢复检查完成之后才允许回写 lastOpenServerIds）
  useEffect(() => {
    if (restoredOnceRef.current || !catalog || vaultStatus === "Locked") return;
    restoredOnceRef.current = true;
    if (
      appSettings["ui.restoreTabsOnStart"] !== "1" &&
      appSettings["ui.restoreTabsOnStart"] !== "true"
    ) {
      restoreCompletedRef.current = true;
      return;
    }
    void invoke<string | null>("get_ui_state", { key: "lastOpenServerIds" })
      .then((raw) => {
        if (!raw) return;
        const ids: string[] = JSON.parse(raw);
        const valid = ids.filter((id) => catalog.servers.some((s) => s.id === id));
        if (valid.length > 0) return batchConnectGroup(valid);
      })
      .catch(() => {})
      .finally(() => {
        restoreCompletedRef.current = true;
      });
  }, [catalog, vaultStatus, appSettings, batchConnectGroup]);

  // 仅当启动恢复完成且已打开服务器集合变化时持久化（避免首次空数组覆盖待恢复列表）
  const openServerIdsKey = useMemo(
    () =>
      JSON.stringify(
        Array.from(new Set(tabs.map((t) => t.serverId).filter((id): id is string => Boolean(id))))
      ),
    [tabs]
  );

  useEffect(() => {
    if (!restoreCompletedRef.current) return;
    void invoke("set_ui_state", {
      key: "lastOpenServerIds",
      value: openServerIdsKey,
    }).catch(() => {});
  }, [openServerIdsKey]);

  // 全局快捷键：Ctrl+K 快速跳转（远程画布/终端/输入框获焦时不抢占） & 裸 F11 沉浸全屏
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      if (e.key === "Escape" && tabCtxMenu) {
        setTabCtxMenu(null);
        return;
      }
      if (e.key === "Escape" && drawerOpen && (tabsRef.current.length > 0 || view !== "workspace")) {
        const hasModal = Boolean(document.querySelector(".fixed.inset-0"));
        if (!hasModal) {
          setDrawerOpen(false);
          return;
        }
      }
      if (e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey && e.key.toLowerCase() === "k") {
        const el = e.target as HTMLElement | null;
        if (el?.closest("canvas, .xterm, input, textarea, select, [contenteditable='true']")) {
          return;
        }
        e.preventDefault();
        setQuickJumpOpen((o) => !o);
      } else if (e.key === "F11" && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) {
        e.preventDefault();
        toggleFullscreen();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [toggleFullscreen, tabCtxMenu, drawerOpen, view]);

  // 拖拽分屏比例
  const startSplitDrag = (axis: "col" | "row") => (e: React.MouseEvent) => {
    e.preventDefault();
    const container = workspaceRef.current;
    if (!container) return;
    const rect = container.getBoundingClientRect();
    const onMove = (ev: MouseEvent) => {
      if (axis === "col") {
        const r = Math.min(0.82, Math.max(0.18, (ev.clientX - rect.left) / Math.max(1, rect.width)));
        setColRatio(r);
      } else {
        const r = Math.min(0.82, Math.max(0.18, (ev.clientY - rect.top) / Math.max(1, rect.height)));
        setRowRatio(r);
      }
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      if (axis === "col") {
        setColRatio((r) => {
          void invoke("set_ui_state", { key: "split.colRatio", value: r.toFixed(4) }).catch(() => {});
          return r;
        });
      } else {
        setRowRatio((r) => {
          void invoke("set_ui_state", { key: "split.rowRatio", value: r.toFixed(4) }).catch(() => {});
          return r;
        });
      }
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  // 计算当前可见分屏槽位列表（保持 DOM 常驻且点击已可见分屏窗格时槽位稳定不互换！）
  const visibleSlots = useMemo(() => {
    const maxSlots = layout === "single" ? 1 : layout === "quad" ? 4 : 2;
    const validIds = new Set(tabs.map((t) => t.id));
    const ordered: string[] = [];
    for (const id of paneOrder) {
      if (validIds.has(id) && !ordered.includes(id)) ordered.push(id);
    }
    for (const t of tabs) {
      if (!ordered.includes(t.id)) ordered.push(t.id);
    }
    const slots = ordered.slice(0, maxSlots);
    if (activeTabId && validIds.has(activeTabId) && !slots.includes(activeTabId)) {
      if (slots.length < maxSlots) slots.unshift(activeTabId);
      else slots[0] = activeTabId;
    }
    return slots;
  }, [tabs, activeTabId, paneOrder, layout]);
  visibleSlotsRef.current = visibleSlots;

  const getSlotStyle = (slotIdx: number): React.CSSProperties => {
    if (layout === "single") {
      return { left: 0, top: 0, width: "100%", height: "100%" };
    }
    const cPct = colRatio * 100;
    const rPct = rowRatio * 100;
    if (layout === "twoCols") {
      return slotIdx === 0
        ? { left: 0, top: 0, width: `${cPct}%`, height: "100%" }
        : { left: `${cPct}%`, top: 0, width: `${100 - cPct}%`, height: "100%" };
    }
    if (layout === "twoRows") {
      return slotIdx === 0
        ? { left: 0, top: 0, width: "100%", height: `${rPct}%` }
        : { left: 0, top: `${rPct}%`, width: "100%", height: `${100 - rPct}%` };
    }
    // quad
    if (slotIdx === 0) return { left: 0, top: 0, width: `${cPct}%`, height: `${rPct}%` };
    if (slotIdx === 1) return { left: `${cPct}%`, top: 0, width: `${100 - cPct}%`, height: `${rPct}%` };
    if (slotIdx === 2) return { left: 0, top: `${rPct}%`, width: `${cPct}%`, height: `${100 - rPct}%` };
    return { left: `${cPct}%`, top: `${rPct}%`, width: `${100 - cPct}%`, height: `${100 - rPct}%` };
  };

  const selectTab = useCallback((id: string) => {
    setActiveTabId(id);
    if (!visibleSlotsRef.current.includes(id)) {
      setPaneOrder((prev) => [id, ...prev.filter((x) => x !== id)]);
    }
    setView("workspace");
  }, []);

  const probeServer = useCallback(async (srv: ServerItem) => {
    try {
      const res = await invoke<PortProbeResult>("probe_server_port", {
        host: srv.host,
        port: srv.port,
      });
      setProbes((prev) => ({ ...prev, [srv.id]: res }));
    } catch {
      // ignore
    }
  }, []);

  const renderTabContent = (tab: SessionTab, isVisible: boolean) => {
    const controlSlotEl =
      !fullscreen && view === "workspace" && tab.id === activeTabId ? titlebarControlSlot : null;
    if (tab.protocol === "rdp") {
      return (
        <RdpWorkbench
          tab={tab}
          visible={isVisible}
          fullscreen={fullscreen}
          controlSlotEl={controlSlotEl}
          registerFrameHandler={registerFrameHandler}
          onReconnect={() => void reconnectTab(tab)}
          onDetach={() => void detachTab(tab)}
          onTogglePauseReconnect={(paused) => {
            void invoke("rdp_set_reconnect_paused", { sessionId: tab.id, paused }).catch(() => {});
            setTabs((prev) =>
              prev.map((t) =>
                t.id === tab.id
                  ? {
                      ...t,
                      reconnectPaused: paused,
                      reconnectInfo: t.reconnectInfo ? { ...t.reconnectInfo, paused } : t.reconnectInfo,
                    }
                  : t
              )
            );
          }}
          onNotify={notify}
        />
      );
    }
    if (tab.protocol === "ssh") {
      const rawSafety = appSettings["ui.aiSafetyMode"];
      const defaultSafetyMode: SafetyMode =
        rawSafety === "readonly" || rawSafety === "autonomous" ? rawSafety : "copilot";
      return (
        <SshWorkbench
          tab={tab}
          visible={isVisible}
          fullscreen={fullscreen}
          registerOutputHandler={registerOutputHandler}
          registerAgentHandler={registerAgentHandler}
          cwd={sshCwds[tab.id] ?? "~"}
          hostInfo={sshHostInfos[tab.id] ?? null}
          resourceHistory={sshResources[tab.id] ?? []}
          transfers={sftpTransfers[tab.id] ?? []}
          defaultSafetyMode={defaultSafetyMode}
          onReconnect={() => void reconnectTab(tab)}
          onDetach={() => void detachTab(tab)}
          onNotify={notify}
        />
      );
    }
    if (tab.krpEndpoint) {
      return (
        <KrpStageCanvas
          sessionId={tab.id}
          title={tab.title}
          sessionState={tab.state}
          statusMessage={tab.statusMessage}
          endpoint={tab.krpEndpoint}
          visible={isVisible}
          active={tab.id === activeTabId}
          fullscreen={fullscreen}
          controlSlotEl={controlSlotEl}
          onReconnect={() => void reconnectTab(tab)}
          onDisconnect={() => closeTab(tab.id)}
          onDetach={() => void detachTab(tab)}
          onNotify={notify}
        />
      );
    }
    return (
      <div className="w-full h-full flex items-center justify-center text-xs text-zinc-500">
        KRP 会话初始化中...
      </div>
    );
  };

  const themePref = appSettings["ui.themePreference"] ?? "dark";
  const isLightTheme =
    themePref === "light" || (themePref === "system" && systemPrefersLight);

  const toggleLightDark = useCallback(() => {
    void handleSettingChanged("ui.themePreference", isLightTheme ? "dark" : "light");
  }, [isLightTheme, handleSettingChanged]);

  const homeFeaturedServers = useMemo(() => {
    const servers = catalog?.servers ?? [];
    if (servers.length === 0) return [];
    const byId = new Map(servers.map((s) => [s.id, s]));
    const picked: ServerItem[] = [];
    const seen = new Set<string>();
    for (const r of catalog?.recents ?? []) {
      const s = byId.get(r.serverId);
      if (s && !seen.has(s.id)) {
        seen.add(s.id);
        picked.push(s);
      }
    }
    for (const fid of catalog?.favorites ?? []) {
      const s = byId.get(fid);
      if (s && !seen.has(s.id)) {
        seen.add(s.id);
        picked.push(s);
      }
    }
    for (const s of servers) {
      if (!seen.has(s.id)) {
        seen.add(s.id);
        picked.push(s);
      }
      if (picked.length >= 8) break;
    }
    return picked.slice(0, 8);
  }, [catalog]);

  return (
    <div
      className="w-screen h-screen flex flex-col ku-shell select-none overflow-hidden"
      onClick={() => setTabCtxMenu(null)}
    >
      {/* 红线 #4：主密码锁定遮罩 */}
      {vaultStatus === "Locked" && (
        <VaultLockScreen
          onUnlocked={(st) => {
            setVaultStatus(st);
            void refreshAll();
            notify("凭据保险库已解锁");
          }}
        />
      )}

      {/* 顶部无边框自绘标题栏 + 融合标签栏（沉浸全屏时自动让出全部画面） */}
      {!fullscreen && (
        <header
          data-tauri-drag-region={!isWebBrowserMode() ? "" : undefined}
          onMouseDown={(e) => {
            if (
              !isWebBrowserMode() &&
              e.button === 0 &&
              e.detail === 1 &&
              (e.target as HTMLElement).closest("button, [data-tab-item], [data-titlebar-control]") ==
                null
            ) {
              void appWin.startDragging();
            }
          }}
          onDoubleClick={(e) => {
            if (
              !isWebBrowserMode() &&
              (e.target as HTMLElement).closest("button, [data-tab-item], [data-titlebar-control]") ==
                null
            ) {
              void appWin.toggleMaximize();
            }
          }}
          className="h-9 shrink-0 ku-titlebar relative z-40 flex items-center pl-2.5 pr-1 gap-1.5 text-xs"
        >
          {/* 品牌标识 */}
          <div className="flex items-center gap-1.5 pr-2.5 border-r ku-divider shrink-0">
            <div className="w-5 h-5 rounded-md bg-gradient-to-br from-blue-600 to-indigo-600 flex items-center justify-center text-[11px] font-bold text-white shadow-xs">
              D
            </div>
            <span className="font-semibold tracking-tight hidden sm:inline">
              DeskHub
            </span>
            <span
              className="hidden md:inline-flex items-center px-1.5 py-px rounded-full text-[9.5px] font-mono ku-chip opacity-80"
              title={`DeskHub v${runtimeInfo?.appVersion ?? "2.0.1"}`}
            >
              v{runtimeInfo?.appVersion ?? "2.0.1"}
            </span>
            {isWebBrowserMode() && (
              <span
                className="inline-flex items-center gap-1 px-1.5 py-px rounded-full text-[9.5px] font-medium bg-sky-600/20 text-sky-400 border border-sky-500/35"
                title="当前运行于 DeskHub Web 远程工作台模式"
              >
                <Globe size={10} /> Web
              </span>
            )}
          </div>

          {/* 融合多标签条（拖拽重排 + 中键关闭 + 右键批处理菜单） */}
          <div className="flex-1 min-w-0 flex items-center gap-1 overflow-x-auto no-scrollbar py-1">
            {tabs.map((tab) => {
              const isActive = view === "workspace" && activeTabId === tab.id;
              const colorDot = tab.colorTag ? COLOR_TAG_DOT[tab.colorTag] : null;
              return (
                <div
                  key={tab.id}
                  data-tab-item
                  draggable
                  onDragStart={(e) => {
                    e.dataTransfer.setData("text/plain", tab.id);
                    e.dataTransfer.effectAllowed = "move";
                    setDragTabId(tab.id);
                  }}
                  onDragOver={(e) => {
                    e.preventDefault();
                    e.dataTransfer.dropEffect = "move";
                  }}
                  onDrop={(e) => {
                    e.preventDefault();
                    const srcId = dragTabId || e.dataTransfer.getData("text/plain");
                    if (!srcId || srcId === tab.id) return;
                    setTabs((prev) => {
                      const from = prev.findIndex((t) => t.id === srcId);
                      const to = prev.findIndex((t) => t.id === tab.id);
                      if (from < 0 || to < 0) return prev;
                      const next = [...prev];
                      const [moved] = next.splice(from, 1);
                      next.splice(to, 0, moved);
                      return next;
                    });
                    setDragTabId(null);
                  }}
                  onDragEnd={(e) => {
                    // §6 P3：拖出主窗口外松手自动拆为独立会话窗口（不断线）
                    const out =
                      e.clientX < -24 ||
                      e.clientY < -24 ||
                      e.clientX > window.innerWidth + 24 ||
                      e.clientY > window.innerHeight + 24;
                    if (out && dragTabId === tab.id) {
                      void detachTab(tab);
                    }
                    setDragTabId(null);
                  }}
                  onClick={() => selectTab(tab.id)}
                  onMouseDown={(e) => {
                    if (e.button === 1) {
                      e.preventDefault();
                      closeTab(tab.id);
                    }
                  }}
                  onContextMenu={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    setTabCtxMenu({ x: e.clientX, y: e.clientY, tabId: tab.id });
                  }}
                  className={`group flex items-center gap-1.5 px-2.5 h-7 rounded-lg cursor-pointer shrink-0 max-w-[200px] border transition ${
                    isActive ? "ku-tab-active font-medium" : "ku-tab-idle"
                  }`}
                >
                  <span
                    className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                      tab.state === "Connected"
                        ? "bg-emerald-400"
                        : tab.state === "Connecting" || tab.state === "Reconnecting"
                        ? "bg-amber-400 animate-pulse"
                        : "bg-rose-500"
                    }`}
                  />
                  {colorDot && <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${colorDot}`} />}
                  <ProtocolBadgeIcon protocol={tab.protocol} size={12} />
                  <span className="truncate text-[11px]">{tab.title}</span>
                  <button
                    onClick={(e) => {
                      e.stopPropagation();
                      closeTab(tab.id);
                    }}
                    className="p-0.5 rounded opacity-60 group-hover:opacity-100 hover:bg-zinc-700"
                    title="关闭标签 (中键)"
                  >
                    <X size={11} />
                  </button>
                </div>
              );
            })}

            <button
              onClick={() => setQuickJumpOpen(true)}
              className="p-1.5 rounded-md text-zinc-500 hover:text-zinc-200 hover:bg-zinc-800 shrink-0"
              title="快速连接 / 跳转 (Ctrl+K)"
            >
              <Plus size={13} />
            </button>
          </div>

          {/* 当前活动远程会话的控制按钮槽位（紧邻 Ctrl+K 左侧；全屏时随顶栏自动隐藏，零画布遮挡） */}
          <div
            ref={setTitlebarControlSlot}
            data-titlebar-control
            className="flex items-center shrink-0 mr-0.5"
          />

          {/* 布局切换与窗口控制 */}
          <div className="flex items-center gap-0.5 shrink-0 pl-1 border-l border-zinc-800">
            <button
              onClick={() => setQuickJumpOpen(true)}
              className="px-2 py-1 rounded hover:bg-zinc-800 text-zinc-400 hover:text-zinc-200 flex items-center gap-1 mr-1"
              title="快速跳转 (Ctrl+K)"
            >
              <Search size={12} />
              <span className="text-[10px] font-mono hidden md:inline">Ctrl+K</span>
            </button>

            {(
              [
                { id: "single", icon: Square, label: "单窗模式" },
                { id: "twoCols", icon: Columns2, label: "左右分屏" },
                { id: "twoRows", icon: Rows2, label: "上下分屏" },
                { id: "quad", icon: Grid2x2, label: "四宫格分屏" },
              ] as const
            ).map((item) => {
              const Icon = item.icon;
              return (
                <button
                  key={item.id}
                  onClick={() => {
                    setLayout(item.id);
                    setView("workspace");
                    void invoke("set_ui_state", { key: "split.layout", value: item.id }).catch(() => {});
                  }}
                  className={`p-1.5 rounded transition ${
                    layout === item.id && view === "workspace"
                      ? "bg-sky-600/25 text-sky-300"
                      : "text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                  }`}
                  title={item.label}
                >
                  <Icon size={13} />
                </button>
              );
            })}

            <button
              onClick={toggleLightDark}
              className="p-1.5 rounded-lg ku-stage-btn ml-0.5"
              title={isLightTheme ? "切换到深色曜石主题" : "切换到浅色纯净主题"}
            >
              {isLightTheme ? <Moon size={13} /> : <Sun size={13} />}
            </button>

            <button
              onClick={toggleFullscreen}
              className="p-1.5 rounded-lg ku-stage-btn"
              title="沉浸全屏 (F11 / Ctrl+Alt+Shift+F)"
            >
              <Maximize2 size={13} />
            </button>

            <div className="w-px h-4 bg-zinc-800 mx-1" />

            {isWebBrowserMode() ? (
              <button
                onClick={() => {
                  void webLogout().finally(() => {
                    window.location.reload();
                  });
                }}
                className="px-2 py-1 rounded-lg text-zinc-400 hover:bg-rose-600/90 hover:text-white flex items-center gap-1 text-[11px] transition"
                title="退出当前 Web 登录会话"
              >
                <LogOut size={12} />
                <span className="hidden sm:inline">退出登录</span>
              </button>
            ) : (
              <>
                {/* 红线 #31：最小化永远仅最小化到任务栏，绝不误进托盘 */}
                <button
                  onClick={() => void appWin.minimize()}
                  className="p-1.5 rounded text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                  title="最小化到任务栏"
                >
                  <Minus size={13} />
                </button>
                <button
                  onClick={() => void appWin.toggleMaximize()}
                  className="p-1.5 rounded text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                  title={isMaximized ? "还原窗口" : "最大化窗口"}
                >
                  <Square size={11} />
                </button>
                <button
                  onClick={() => void appWin.close()}
                  className="p-1.5 rounded text-zinc-400 hover:bg-rose-600 hover:text-white"
                  title="关闭窗口"
                >
                  <X size={14} />
                </button>
              </>
            )}
          </div>
        </header>
      )}

      {/* 主工作区：40px 极简窄侧边图标条 + 可折叠资产抽屉 + 主内容区 */}
      <div className="flex-1 min-h-0 flex overflow-hidden">
        {!fullscreen && (
          <aside className="w-11 shrink-0 ku-rail flex flex-col items-center py-2 justify-between">
            <div className="flex flex-col items-center gap-1.5">
              <button
                onClick={() => setDrawerOpen((o) => !o)}
                className={`w-8 h-8 rounded-lg flex items-center justify-center transition ${
                  drawerOpen
                    ? "bg-sky-600/20 text-sky-400"
                    : "text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                }`}
                title="展开/收起服务器目录抽屉"
              >
                <PanelLeft size={16} />
              </button>
              <button
                onClick={() => setView("workspace")}
                className={`w-8 h-8 rounded-lg flex items-center justify-center transition ${
                  view === "workspace"
                    ? "bg-sky-600/20 text-sky-400"
                    : "text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                }`}
                title="远程会话工作区"
              >
                <Monitor size={16} />
              </button>
              <button
                onClick={() => setView("overview")}
                className={`w-8 h-8 rounded-lg flex items-center justify-center transition relative ${
                  view === "overview"
                    ? "bg-sky-600/20 text-sky-400"
                    : "text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                }`}
                title="会话卡片总览网格"
              >
                <LayoutGrid size={16} />
                {tabs.length > 0 && (
                  <span className="absolute -top-0.5 -right-0.5 min-w-[14px] h-[14px] px-0.5 rounded-full bg-sky-600 text-[9px] text-white flex items-center justify-center font-mono">
                    {tabs.length}
                  </span>
                )}
              </button>
              <button
                onClick={() => setRelayModalOpen(true)}
                className="w-8 h-8 rounded-lg flex items-center justify-center text-violet-400 hover:bg-zinc-800 transition"
                title="KuKu 自建中继节点与分享码管理"
              >
                <Wifi size={16} />
              </button>
              <button
                onClick={() => setCredModalOpen(true)}
                className="w-8 h-8 rounded-lg flex items-center justify-center text-amber-400 hover:bg-zinc-800 transition"
                title="凭据档案库 (AES-256-GCM)"
              >
                <KeyRound size={16} />
              </button>
              <button
                onClick={() => setGatewayModalOpen(true)}
                className="w-8 h-8 rounded-lg flex items-center justify-center text-cyan-400 hover:bg-zinc-800 transition"
                title="RD Gateway (TSG) 网关管理"
              >
                <Network size={16} />
              </button>
              <button
                onClick={() => setSmartGroupModalOpen(true)}
                className="w-8 h-8 rounded-lg flex items-center justify-center text-emerald-400 hover:bg-zinc-800 transition"
                title="智能分组规则管理"
              >
                <Sparkles size={16} />
              </button>
            </div>

            <div className="flex flex-col items-center gap-1.5">
              {runtimeInfo && !runtimeInfo.isDpapiMode && vaultStatus === "Unlocked" && (
                <button
                  onClick={() =>
                    void invoke<VaultStatus>("lock_vault")
                      .then((st) => setVaultStatus(st))
                      .catch((err) => notify(String(err)))
                  }
                  className="w-8 h-8 rounded-lg flex items-center justify-center text-zinc-400 hover:bg-zinc-800 hover:text-amber-400 transition"
                  title="立即锁定凭据保险库"
                >
                  <Lock size={15} />
                </button>
              )}
              <button
                onClick={() => setView((v) => (v === "settings" ? "workspace" : "settings"))}
                className={`w-8 h-8 rounded-lg flex items-center justify-center transition ${
                  view === "settings"
                    ? "bg-sky-600/20 text-sky-400"
                    : "text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                }`}
                title="系统设置"
              >
                <Settings size={16} />
              </button>
            </div>
          </aside>
        )}

        {/* 主内容舞台（100% 恒定尺寸，左侧资产目录作为真正浮窗叠在其上，绝不挤压画布触发 RDP/KRP 重算尺寸！） */}
        <main className="flex-1 min-w-0 min-h-0 relative ku-shell overflow-hidden">
          {/* 1. 所有活动会话保持常驻挂载（不因切换视图或标签丢失 xterm / RDP / WebCodecs 状态） */}
          <div
            ref={workspaceRef}
            className={`absolute inset-0 ${view === "workspace" ? "block" : "invisible pointer-events-none"}`}
          >
            {tabs.length === 0 ? (
              <div className="w-full h-full overflow-y-auto p-6 md:p-8">
                <div className="max-w-5xl mx-auto space-y-5">
                  {/* 上层 Bento 双栏：左 KuKu 点阵主舞台卡片 + 右 极速发起连接卡 */}
                  <div className="grid grid-cols-1 lg:grid-cols-12 gap-5">
                    {/* 左：点阵画布主舞台（借鉴 KuKu Remote home.png Hero 风格） */}
                    <div className="lg:col-span-7 rounded-2xl ku-card ku-dot-grid p-6 flex flex-col justify-between gap-5 min-h-[270px]">
                      <div className="space-y-3">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-[11px] font-medium bg-blue-600/12 text-blue-500 border border-blue-500/25">
                            <ShieldCheck size={12} /> Rust 原生多协议工作台
                          </span>
                          <span className="inline-flex items-center gap-1 px-2.5 py-1 rounded-full text-[11px] font-medium bg-emerald-500/12 text-emerald-500 border border-emerald-500/25">
                            {runtimeInfo?.krpCloudDisabled !== false ? "KuKu 零云端 · 纯直连/自建" : "KuKu KRP"}
                          </span>
                        </div>
                        <div>
                          <h1 className="text-xl font-bold tracking-tight">
                            DeskHub 统一远程控制中心
                          </h1>
                          <p className="text-xs ku-muted leading-relaxed mt-1.5 max-w-lg">
                            单窗流畅驾驭 Windows FreeRDP 3 硬件级桌面、Linux SSH + 双栏 SFTP + AI 运维，以及
                            KuKu Remote (KRP) 高帧率音画同传与局域网/自建中继穿透。
                          </p>
                        </div>
                      </div>

                      {/* 内嵌 KuKu 局域网发现快速面板 */}
                      <div className="rounded-xl ku-card p-3.5 space-y-2.5">
                        <div className="flex items-center justify-between gap-2">
                          <div className="flex items-center gap-2 text-xs font-semibold">
                            <Radar size={14} className="text-violet-500" />
                            <span>局域网 KuKu 被控端发现</span>
                            <span className="text-[10px] font-mono ku-muted">UDP 17588</span>
                          </div>
                          <button
                            onClick={() => void handleHomeScanLan()}
                            disabled={homeScanningLan}
                            className="px-2.5 py-1 rounded-lg ku-chip hover:border-blue-500/60 text-[11px] font-medium disabled:opacity-50"
                          >
                            {homeScanningLan ? "扫描中..." : "立即扫描"}
                          </button>
                        </div>

                        {homeLanPeers.length > 0 ? (
                          <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                            {homeLanPeers.slice(0, 4).map((peer) => (
                              <div
                                key={peer.hostId}
                                className="flex items-center justify-between gap-2 px-2.5 py-2 rounded-xl ku-chip"
                              >
                                <div className="min-w-0">
                                  <div className="text-xs font-medium truncate">{peer.hostName}</div>
                                  <div className="text-[10px] font-mono ku-muted truncate">
                                    {peer.addr} · {peer.platform}
                                  </div>
                                </div>
                                <div className="flex items-center gap-1 shrink-0">
                                  <button
                                    onClick={() => saveDiscoveredKrp(peer)}
                                    className="p-1.5 rounded-lg ku-stage-btn"
                                    title="保存为资产服务器"
                                  >
                                    <BookmarkPlus size={12} />
                                  </button>
                                  <button
                                    onClick={() => void connectDiscoveredKrp(peer)}
                                    className="px-2 py-1 rounded-lg ku-primary-btn text-[11px] font-medium"
                                  >
                                    直连
                                  </button>
                                </div>
                              </div>
                            ))}
                          </div>
                        ) : (
                          <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] ku-muted">
                            <span>局域网内打开 KuKu 被控端后，点击「立即扫描」即可免配置毫秒直连</span>
                            {runtimeInfo && (
                              <span className="font-mono text-[10px]">
                                资产 {catalog?.servers.length ?? 0} · 中继 {catalog?.relays.length ?? 0} · Schema v
                                {runtimeInfo.schemaVersion}
                              </span>
                            )}
                          </div>
                        )}
                      </div>
                    </div>

                    {/* 右：极速直连控制卡（借鉴 KuKu Remote 右侧快速连接面板） */}
                    <div className="lg:col-span-5 rounded-2xl ku-card p-6 flex flex-col justify-between gap-4">
                      <div className="space-y-4">
                        <div className="flex items-center justify-between">
                          <h2 className="text-sm font-semibold flex items-center gap-2">
                            <Zap size={15} className="text-blue-500" />
                            快速发起远程控制
                          </h2>
                          <span className="text-[10px] font-mono ku-muted">
                            {homeProto === "krp" ? "TCP/UDP 17582" : homeProto === "rdp" ? "TCP 3389" : "TCP 22"}
                          </span>
                        </div>

                        {/* 分段协议切换器 */}
                        <div className="grid grid-cols-3 gap-1 p-1 rounded-xl ku-segment-bg text-xs">
                          {(
                            [
                              { id: "krp", label: "KuKu KRP" },
                              { id: "rdp", label: "Windows RDP" },
                              { id: "ssh", label: "Linux SSH" },
                            ] as const
                          ).map((item) => (
                            <button
                              key={item.id}
                              type="button"
                              onClick={() => setHomeProto(item.id)}
                              className={`py-1.5 rounded-lg font-medium transition ${
                                homeProto === item.id ? "ku-segment-active" : "ku-muted hover:text-zinc-200"
                              }`}
                            >
                              {item.label}
                            </button>
                          ))}
                        </div>

                        <form
                          onSubmit={async (e) => {
                            e.preventDefault();
                            if (homeConnecting || !homeTarget.trim()) return;
                            setHomeConnecting(true);
                            try {
                              const ok = await handleQuickConnect(
                                homeProto,
                                homeTarget.trim(),
                                homeRelayId || null
                              );
                              if (ok) setHomeTarget("");
                            } finally {
                              setHomeConnecting(false);
                            }
                          }}
                          className="space-y-3"
                        >
                          <div className="space-y-1.5">
                            <label className="text-[11px] ku-muted block">
                              {homeProto === "krp"
                                ? "局域网 IP[:17582] 或 9 位 KuKu 设备码"
                                : homeProto === "rdp"
                                ? "目标主机 IP[:3389] 或 [用户@]主机"
                                : "SSH 目标 [root@]IP[:22]"}
                            </label>
                            <input
                              value={homeTarget}
                              onChange={(e) => setHomeTarget(e.target.value)}
                              placeholder={
                                homeProto === "krp"
                                  ? "192.168.1.10 或 123 456 789"
                                  : homeProto === "rdp"
                                  ? "192.168.1.20:3389"
                                  : "root@10.0.0.8:22"
                              }
                              className="w-full px-3.5 py-2.5 rounded-xl ku-input font-mono text-sm"
                            />
                          </div>

                          {homeProto === "krp" && (catalog?.relays.length ?? 0) > 0 && (
                            <div className="space-y-1">
                              <label className="text-[11px] ku-muted block">
                                自建中继节点（输入 9 位码穿透时生效）
                              </label>
                              <select
                                value={homeRelayId}
                                onChange={(e) => setHomeRelayId(e.target.value)}
                                className="w-full px-3 py-2 rounded-xl ku-input text-xs"
                              >
                                <option value="">
                                  默认首个中继（{catalog?.relays[0]?.name}）
                                </option>
                                {(catalog?.relays ?? []).map((r) => (
                                  <option key={r.id} value={r.id}>
                                    {r.name} ({r.connectionMode === "relay_only" ? "强制中继" : "P2P优先"})
                                  </option>
                                ))}
                              </select>
                            </div>
                          )}

                          <button
                            type="submit"
                            disabled={homeConnecting}
                            className="w-full py-2.5 rounded-xl ku-primary-btn text-xs font-semibold flex items-center justify-center gap-1.5 shadow-sm disabled:opacity-60"
                          >
                            {homeConnecting ? "正在连接..." : "立即连接"} <ArrowRight size={14} />
                          </button>
                        </form>
                      </div>

                      <div className="flex flex-wrap items-center gap-2 pt-2 border-t ku-divider text-[11px]">
                        <button
                          onClick={() => setServerModal({ open: true, initial: null })}
                          className="px-2.5 py-1.5 rounded-lg ku-chip hover:border-blue-500/50 flex items-center gap-1 font-medium"
                        >
                          <Plus size={12} /> 新增服务器
                        </button>
                        <button
                          onClick={() => setRelayModalOpen(true)}
                          className="px-2.5 py-1.5 rounded-lg ku-chip hover:border-violet-500/50 flex items-center gap-1 font-medium"
                        >
                          <Wifi size={12} className="text-violet-400" /> 自建中继
                        </button>
                        <button
                          onClick={() => setQuickJumpOpen(true)}
                          className="px-2.5 py-1.5 rounded-lg ku-chip hover:border-blue-500/50 flex items-center gap-1 font-medium ml-auto"
                        >
                          <Search size={12} /> Ctrl+K
                        </button>
                      </div>
                    </div>
                  </div>

                  {/* 下层：最近访问 / 常用主机卡片墙 */}
                  {homeFeaturedServers.length > 0 && (
                    <div className="space-y-2.5">
                      <div className="flex items-center justify-between px-0.5">
                        <div className="flex items-center gap-2 text-xs font-semibold">
                          <Clock size={13} className="text-blue-500" />
                          <span>常用与最近主机</span>
                        </div>
                        <span className="text-[11px] ku-muted">
                          点击卡片立即在标签页中打开
                        </span>
                      </div>
                      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
                        {homeFeaturedServers.map((srv) => {
                          const proto = effectiveProtocol(srv);
                          const isFav = catalog?.favorites.includes(srv.id);
                          const pillCls =
                            proto === "krp"
                              ? "bg-violet-500/15 text-violet-400 border-violet-500/25"
                              : proto === "ssh"
                              ? "bg-emerald-500/15 text-emerald-400 border-emerald-500/25"
                              : "bg-sky-500/15 text-sky-400 border-sky-500/25";
                          return (
                            <button
                              key={srv.id}
                              onClick={() => void connectServer(srv)}
                              className="group text-left rounded-2xl ku-card hover:border-blue-500/60 p-3.5 transition space-y-2"
                            >
                              <div className="flex items-center justify-between gap-2">
                                <div className="flex items-center gap-1.5 min-w-0">
                                  <ProtocolBadgeIcon protocol={proto} size={14} />
                                  <span className="text-xs font-semibold truncate">{srv.name}</span>
                                </div>
                                <span
                                  className={`px-1.5 py-0.5 rounded-md border text-[9px] font-semibold uppercase shrink-0 ${pillCls}`}
                                >
                                  {proto}
                                </span>
                              </div>
                              <div className="flex items-center justify-between gap-2 text-[11px] font-mono ku-muted">
                                <span className="truncate">
                                  {srv.host}:{srv.port}
                                </span>
                                {isFav && <Star size={11} className="text-amber-400 fill-amber-400 shrink-0" />}
                              </div>
                            </button>
                          );
                        })}
                      </div>
                    </div>
                  )}
                </div>
              </div>
            ) : (
              <>
                {tabs.map((tab) => {
                  const slotIdx = visibleSlots.indexOf(tab.id);
                  const isVisible = view === "workspace" && slotIdx >= 0;
                  const isFocused = activeTabId === tab.id;
                  const style: React.CSSProperties =
                    slotIdx >= 0
                      ? getSlotStyle(slotIdx)
                      : { left: 0, top: 0, width: "100%", height: "100%" };
                  return (
                    <div
                      key={tab.id}
                      style={style}
                      onMouseDown={() => {
                        if (activeTabId !== tab.id) setActiveTabId(tab.id);
                      }}
                      className={`absolute overflow-hidden ${
                        slotIdx >= 0 ? "visible z-10" : "invisible pointer-events-none z-0"
                      } ${
                        layout !== "single" && slotIdx >= 0
                          ? isFocused
                            ? "ring-1 ring-inset ring-sky-500/70"
                            : "ring-1 ring-inset ring-zinc-800"
                          : ""
                      }`}
                    >
                      {renderTabContent(tab, isVisible)}
                    </div>
                  );
                })}

                {/* 可拖拽分屏条（双击还原 50/50） */}
                {(layout === "twoCols" || layout === "quad") && (
                  <div
                    style={{ left: `calc(${colRatio * 100}% - 3px)` }}
                    onMouseDown={startSplitDrag("col")}
                    onDoubleClick={() => {
                      setColRatio(0.5);
                      void invoke("set_ui_state", { key: "split.colRatio", value: "0.5" }).catch(() => {});
                    }}
                    title="拖拽调整左右分屏比例，双击还原 50/50"
                    className="absolute top-0 bottom-0 w-1.5 z-20 cursor-col-resize hover:bg-sky-500/60 transition-colors"
                  />
                )}
                {(layout === "twoRows" || layout === "quad") && (
                  <div
                    style={{ top: `calc(${rowRatio * 100}% - 3px)` }}
                    onMouseDown={startSplitDrag("row")}
                    onDoubleClick={() => {
                      setRowRatio(0.5);
                      void invoke("set_ui_state", { key: "split.rowRatio", value: "0.5" }).catch(() => {});
                    }}
                    title="拖拽调整上下分屏比例，双击还原 50/50"
                    className="absolute left-0 right-0 h-1.5 z-20 cursor-row-resize hover:bg-sky-500/60 transition-colors"
                  />
                )}
              </>
            )}
          </div>

          {/* 2. 会话卡片总览网格 */}
          {view === "overview" && (
            <div className="absolute inset-0 z-30 ku-shell overflow-y-auto p-6">
              <div className="flex items-center justify-between mb-5">
                <div>
                  <h2 className="text-base font-semibold">活动会话总览</h2>
                  <p className="text-xs ku-muted">
                    共 {tabs.length} 个主窗口活动连接，点击卡片即可秒切进入操作
                  </p>
                </div>
                {tabs.length > 0 && (
                  <button
                    onClick={() => closeTabs(tabs.map((t) => t.id))}
                    className="px-3 py-1.5 rounded-lg bg-rose-950/60 border border-rose-500/30 text-rose-300 text-xs hover:bg-rose-900/60"
                  >
                    断开全部会话
                  </button>
                )}
              </div>

              {tabs.length === 0 ? (
                <div className="py-20 text-center text-xs ku-muted">
                  当前没有运行中的远程会话，请从左侧目录双击服务器连接。
                </div>
              ) : (
                <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 gap-4">
                  {tabs.map((tab) => {
                    const lastRes = sshResources[tab.id]?.[sshResources[tab.id].length - 1];
                    return (
                      <div
                        key={tab.id}
                        onClick={() => selectTab(tab.id)}
                        className="group rounded-2xl ku-card hover:border-blue-500/60 p-4 cursor-pointer transition flex flex-col justify-between gap-3"
                      >
                        <div className="flex items-start justify-between gap-2">
                          <div className="flex items-center gap-2 min-w-0">
                            <ProtocolBadgeIcon protocol={tab.protocol} size={16} />
                            <div className="min-w-0">
                              <div className="text-sm font-semibold truncate">
                                {tab.title}
                              </div>
                              <div className="text-[11px] font-mono ku-muted truncate">
                                {tab.host}:{tab.port}
                              </div>
                            </div>
                          </div>
                          <span
                            className={`px-1.5 py-0.5 rounded-md text-[10px] uppercase shrink-0 ${
                              tab.state === "Connected"
                                ? "bg-emerald-500/15 text-emerald-400"
                                : tab.state === "Disconnected" || tab.state === "Failed"
                                ? "bg-rose-500/15 text-rose-400"
                                : "bg-amber-500/15 text-amber-300"
                            }`}
                          >
                            {tab.state}
                          </span>
                        </div>

                        <div className="text-[11px] ku-muted font-mono ku-chip rounded-xl px-2.5 py-2">
                          {tab.protocol === "ssh" && lastRes ? (
                            <div className="flex justify-between">
                              <span>CPU {lastRes.cpuPercent.toFixed(0)}%</span>
                              <span>MEM {lastRes.memPercent.toFixed(0)}%</span>
                              <span>LOAD {lastRes.load1m.toFixed(2)}</span>
                            </div>
                          ) : tab.protocol === "krp" ? (
                            <div className="truncate">
                              {tab.krpEndpoint?.transportLabel || "KRP"} ·{" "}
                              {tab.krpEndpoint?.encryptionLabel ||
                                (tab.krpEndpoint?.isE2ee ? "E2EE 加密" : "直连")}
                            </div>
                          ) : (
                            <div>
                              分辨率 {tab.desktopWidth} × {tab.desktopHeight}
                            </div>
                          )}
                        </div>

                        <div className="flex items-center justify-end gap-1.5 pt-1">
                          <button
                            onClick={(e) => {
                              e.stopPropagation();
                              void detachTab(tab);
                            }}
                            className="px-2 py-1 rounded-lg ku-chip hover:border-blue-500/50 text-[11px] flex items-center gap-1"
                          >
                            <ExternalLink size={11} /> 独立窗
                          </button>
                          <button
                            onClick={(e) => {
                              e.stopPropagation();
                              closeTab(tab.id);
                            }}
                            className="px-2 py-1 rounded-lg ku-chip hover:bg-rose-600 hover:border-rose-600 text-[11px] hover:text-white"
                          >
                            断开
                          </button>
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          )}

          {/* 3. 系统设置页面 */}
          {view === "settings" && (
            <div className="absolute inset-0 z-30 bg-zinc-950">
              <SettingsView
                runtimeInfo={runtimeInfo}
                catalog={catalog}
                appSettings={appSettings}
                onSettingChanged={handleSettingChanged}
                onRefreshAll={refreshAll}
                onNotify={notify}
              />
            </div>
          )}

          {/* 左侧资产目录浮窗（绝对定位叠于画布之上，展开/收起零挤压、零触发 RDP/KRP 重算尺寸！） */}
          {!fullscreen && drawerOpen && (
            <>
              {(tabs.length > 0 || view !== "workspace") && (
                <div
                  onMouseDown={(e) => {
                    e.stopPropagation();
                    setDrawerOpen(false);
                  }}
                  className="absolute inset-0 z-30 bg-black/20 backdrop-blur-[1px]"
                />
              )}
              <div
                onMouseDown={(e) => e.stopPropagation()}
                className="absolute left-0 top-0 bottom-0 z-40 shadow-2xl"
              >
                <CatalogDrawer
                  catalog={catalog}
                  probes={probes}
                  onProbeServer={(srv) => void probeServer(srv)}
                  onConnectServer={(srv) => {
                    setDrawerOpen(false);
                    void connectServer(srv);
                  }}
                  onBatchConnectGroup={(ids) => {
                    setDrawerOpen(false);
                    void batchConnectGroup(ids);
                  }}
                  onQuickConnect={async (proto, target) => {
                    const ok = await handleQuickConnect(proto, target);
                    if (ok) setDrawerOpen(false);
                    return ok;
                  }}
                  onAddServer={(groupId) => setServerModal({ open: true, initial: null, groupId })}
                  onEditServer={(srv) => setServerModal({ open: true, initial: srv })}
                  onDeleteServer={(srv) => {
                    void invoke("delete_server", { serverId: srv.id })
                      .then(() => notify(`已删除服务器：${srv.name}`))
                      .catch((err) => notify(`删除失败：${String(err)}`));
                  }}
                  onToggleFavorite={(srv, fav) => {
                    void invoke("set_favorite", { serverId: srv.id, favorite: fav }).catch((err) =>
                      notify(String(err))
                    );
                  }}
                  onBatchAdd={(groupId) => setBatchAddModal({ open: true, groupId })}
                  onAddGroup={(parentId) => setGroupModal({ open: true, initial: null, parentId })}
                  onEditGroup={(group) => setGroupModal({ open: true, initial: group })}
                  onDeleteGroup={(group) => {
                    void invoke("delete_group", { groupId: group.id })
                      .then(() => notify(`已删除分组：${group.name}`))
                      .catch((err) => notify(`删除分组失败：${String(err)}`));
                  }}
                  onConnectDiscoveredKrp={(peer) => {
                    setDrawerOpen(false);
                    void connectDiscoveredKrp(peer);
                  }}
                  onSaveDiscoveredKrp={saveDiscoveredKrp}
                  onClose={() => setDrawerOpen(false)}
                  onNotify={notify}
                />
              </div>
            </>
          )}
        </main>
      </div>

      {/* 标签右键菜单（关闭其他 / 关闭右侧 / 关闭全部 / 拆出独立窗口 / 重连） */}
      {tabCtxMenu && (
        <div
          style={{
            left: Math.max(8, Math.min(tabCtxMenu.x, window.innerWidth - 190)),
            top: Math.max(8, Math.min(tabCtxMenu.y, window.innerHeight - 280)),
          }}
          onMouseDown={(e) => e.stopPropagation()}
          onClick={(e) => e.stopPropagation()}
          className="fixed z-50 w-44 rounded-xl ku-popover py-1 text-xs"
        >
          {(() => {
            const target = tabs.find((t) => t.id === tabCtxMenu.tabId);
            if (!target) return null;
            const idx = tabs.findIndex((t) => t.id === target.id);
            const isPaused = target.reconnectPaused ?? target.reconnectInfo?.paused ?? false;
            return (
              <>
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    void reconnectTab(target);
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-zinc-800 flex items-center gap-2"
                >
                  <RefreshCw size={12} /> 重新连接
                </button>
                {target.protocol === "rdp" && (
                  <>
                    <button
                      onClick={async () => {
                        setTabCtxMenu(null);
                        try {
                          const saved = await invoke<string>("rdp_save_screenshot", {
                            sessionId: target.id,
                          });
                          notify(`截图已保存：${saved}`);
                        } catch (err) {
                          notify(`截图失败：${String(err)}`);
                        }
                      }}
                      className="w-full px-3 py-1.5 text-left hover:bg-zinc-800 flex items-center gap-2"
                    >
                      <Camera size={12} /> 截取远程画面
                    </button>
                    <button
                      onClick={() => {
                        setTabCtxMenu(null);
                        const paused = !isPaused;
                        void invoke("rdp_set_reconnect_paused", { sessionId: target.id, paused }).catch(() => {});
                        setTabs((prev) =>
                          prev.map((t) =>
                            t.id === target.id
                              ? {
                                  ...t,
                                  reconnectPaused: paused,
                                  reconnectInfo: t.reconnectInfo
                                    ? { ...t.reconnectInfo, paused }
                                    : t.reconnectInfo,
                                }
                              : t
                          )
                        );
                        notify(paused ? "已暂停该会话自动重连" : "已恢复该会话自动重连");
                      }}
                      className="w-full px-3 py-1.5 text-left hover:bg-zinc-800 flex items-center gap-2"
                    >
                      {isPaused ? <Play size={12} /> : <Pause size={12} />}
                      {isPaused ? "恢复自动重连" : "暂停自动重连"}
                    </button>
                  </>
                )}
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    void detachTab(target);
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-zinc-800 flex items-center gap-2"
                >
                  <ExternalLink size={12} /> 拆出独立窗口
                </button>
                <div className="my-1 border-t border-zinc-800" />
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    tabs
                      .filter(
                        (t) =>
                          t.protocol === "rdp" ||
                          t.protocol === "ssh" ||
                          Boolean(t.serverId || t.krpQuickParams)
                      )
                      .forEach((t) => void reconnectTab(t));
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-zinc-800"
                >
                  全部重新连接
                </button>
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    closeTabs(tabs.filter((t) => t.id !== target.id).map((t) => t.id));
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-zinc-800"
                >
                  关闭其他标签
                </button>
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    closeTabs(tabs.slice(idx + 1).map((t) => t.id));
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-zinc-800"
                >
                  关闭右侧标签
                </button>
                <button
                  onClick={() => {
                    setTabCtxMenu(null);
                    closeTabs(tabs.map((t) => t.id));
                  }}
                  className="w-full px-3 py-1.5 text-left hover:bg-rose-950 text-rose-300"
                >
                  关闭全部标签
                </button>
              </>
            );
          })()}
        </div>
      )}

      {/* 底部可选状态栏（对应 §4.4 `ui.showStatusBar`: auto=有会话时隐藏 / always / never） */}
      {!fullscreen &&
        appSettings["ui.showStatusBar"] !== "never" &&
        appSettings["ui.showStatusBar"] !== "false" &&
        !(appSettings["ui.showStatusBar"] === "auto" && tabs.length > 0) && (
        <footer className="h-6 shrink-0 ku-drawer border-r-0 border-t ku-divider px-3 flex items-center justify-between text-[11px] font-mono ku-muted">
          <div className="flex items-center gap-3">
            <span>活动会话：{tabs.length}</span>
            <span>资产：{catalog?.servers.length ?? 0}</span>
            <span>布局：{layout}</span>
          </div>
          <div className="flex items-center gap-3">
            {runtimeInfo && (
              <>
                <span className="font-semibold">DeskHub v{runtimeInfo.appVersion}</span>
                <span>{runtimeInfo.rdpEngineName}</span>
                <span>Schema v{runtimeInfo.schemaVersion}</span>
                <span className="text-emerald-400/90">
                  {runtimeInfo.krpCloudDisabled ? "KRP 零云端" : "KRP"}
                </span>
                <span>{runtimeInfo.isDpapiMode ? "DPAPI 免密" : `主密码:${vaultStatus}`}</span>
              </>
            )}
          </div>
        </footer>
      )}

      {/* 红线 #28：单 WebView2 内部沉浸全屏悬浮切换栏 + 键盘快切 HUD */}
      <FullscreenOverlay
        active={fullscreen}
        tabs={tabs}
        activeTabId={activeTabId}
        position={fsPosition}
        triggerMode={fsTriggerMode}
        pinned={fsPinned}
        onTogglePin={() => {
          const next = !fsPinned;
          setFsPinned(next);
          void handleSettingChanged("ui.barPinned", next ? "1" : "0");
        }}
        onChangePosition={(pos) => {
          setFsPosition(pos);
          void handleSettingChanged("ui.barPosition", pos);
        }}
        onSelectTab={selectTab}
        onCloseTab={closeTab}
        onExitFullscreen={toggleFullscreen}
        onNotify={notify}
      />

      {/* 各类业务弹窗 */}
      {serverModal.open && catalog && (
        <ServerEditModal
          catalog={catalog}
          initial={serverModal.initial}
          defaultGroupId={serverModal.groupId}
          onClose={() => setServerModal({ open: false })}
          onSaved={() => notify("服务器已保存")}
        />
      )}

      {batchAddModal.open && catalog && (
        <BatchAddModal
          catalog={catalog}
          defaultGroupId={batchAddModal.groupId}
          onClose={() => setBatchAddModal({ open: false })}
        />
      )}

      {groupModal.open && catalog && (
        <GroupEditModal
          catalog={catalog}
          initial={groupModal.initial}
          defaultParentId={groupModal.parentId}
          onClose={() => setGroupModal({ open: false })}
        />
      )}

      {credModalOpen && catalog && (
        <CredentialManagerModal
          catalog={catalog}
          onClose={() => setCredModalOpen(false)}
          onNotify={notify}
        />
      )}

      {relayModalOpen && catalog && (
        <RelayManagerModal
          catalog={catalog}
          onClose={() => setRelayModalOpen(false)}
          onNotify={notify}
        />
      )}

      {gatewayModalOpen && catalog && (
        <GatewayManagerModal
          catalog={catalog}
          onClose={() => setGatewayModalOpen(false)}
          onNotify={notify}
        />
      )}

      {smartGroupModalOpen && catalog && (
        <SmartGroupManagerModal
          catalog={catalog}
          onClose={() => setSmartGroupModalOpen(false)}
          onNotify={notify}
        />
      )}

      {closeConfirmOpen && (
        <CloseConfirmModal
          onClose={() => setCloseConfirmOpen(false)}
          onUpdated={() => void refreshAll()}
        />
      )}

      {quickJumpOpen && (
        <QuickJumpModal
          servers={catalog?.servers ?? []}
          onSelect={(srv) => void connectServer(srv)}
          onClose={() => setQuickJumpOpen(false)}
        />
      )}

      {hostKeyQueue[0] && (
        <HostKeyPromptModal
          prompt={hostKeyQueue[0]}
          onResolve={(accept) => {
            const current = hostKeyQueue[0];
            if (current) {
              void invoke("resolve_host_key", {
                promptId: current.promptId,
                accept,
              }).catch(() => {});
            }
            setHostKeyQueue((prev) => prev.slice(1));
          }}
        />
      )}

      {rdpAuthQueue[0] && (
        <RdpAuthPromptModal
          prompt={rdpAuthQueue[0]}
          onSubmit={({ username, domain, password, saveToServer }) => {
            const current = rdpAuthQueue[0];
            setRdpAuthQueue((prev) => prev.slice(1));
            if (current) {
              void invoke("resolve_rdp_auth", {
                promptId: current.promptId,
                accept: true,
                username,
                domain: domain || null,
                password,
                saveForServerId: saveToServer ? current.serverId ?? null : null,
              })
                .then(() => {
                  if (saveToServer) notify("凭据已加密保存并绑定到此服务器");
                })
                .catch((err) => notify(`凭据保存提示：${String(err)}`));
            }
          }}
          onCancel={() => {
            const current = rdpAuthQueue[0];
            setRdpAuthQueue((prev) => prev.slice(1));
            if (current) {
              void invoke("resolve_rdp_auth", {
                promptId: current.promptId,
                accept: false,
                username: null,
                domain: null,
                password: null,
                saveForServerId: null,
              }).catch(() => {});
            }
          }}
        />
      )}

      {sshAuthQueue[0] && (
        <SshAuthPromptModal
          prompt={sshAuthQueue[0]}
          onSubmit={({ username, password, privateKeyPath, passphrase, saveToServer }) => {
            const current = sshAuthQueue[0];
            setSshAuthQueue((prev) => prev.slice(1));
            if (current) {
              void invoke("resolve_ssh_auth", {
                promptId: current.promptId,
                accept: true,
                username,
                password,
                privateKeyPath,
                passphrase,
                saveForServerId: saveToServer ? current.serverId ?? null : null,
              })
                .then(() => {
                  if (saveToServer) notify("SSH 凭据已加密保存并绑定到此服务器");
                })
                .catch((err) => notify(`SSH 凭据处理提示：${String(err)}`));
            }
          }}
          onCancel={() => {
            const current = sshAuthQueue[0];
            setSshAuthQueue((prev) => prev.slice(1));
            if (current) {
              void invoke("resolve_ssh_auth", {
                promptId: current.promptId,
                accept: false,
                username: null,
                password: null,
                privateKeyPath: null,
                passphrase: null,
                saveForServerId: null,
              }).catch(() => {});
            }
          }}
        />
      )}

      {dangerQueue[0] && (
        <DangerCommandModal
          prompt={dangerQueue[0]}
          onResolve={(proceed) => {
            const current = dangerQueue[0];
            if (current) {
              if (proceed) {
                const payload =
                  current.isMultiline && current.fullInput
                    ? current.fullInput
                    : current.fullInput || "\r";
                void invoke("ssh_input", {
                  sessionId: current.sessionId,
                  text: payload,
                  bypassDanger: true,
                }).catch(() => {});
              } else if (!current.isMultiline) {
                void invoke("ssh_input", {
                  sessionId: current.sessionId,
                  text: "\u0003",
                  bypassDanger: true,
                }).catch(() => {});
              }
            }
            setDangerQueue((prev) => prev.slice(1));
          }}
        />
      )}

      {krpAuthQueue[0] && (
        <KrpDynamicAuthModal
          notice={krpAuthQueue[0]}
          onClose={() => setKrpAuthQueue((prev) => prev.slice(1))}
        />
      )}

      {krpHostKeyNotice && (
        <KrpHostKeyChangedModal
          notice={krpHostKeyNotice.notice}
          busy={krpRetrustBusy}
          onRetrust={() => void handleRetrustKrpHostKey()}
          onCancel={() => {
            pendingKrpRetriesRef.current.delete(krpHostKeyNotice.sessionId);
            setKrpHostKeyNotice(null);
          }}
        />
      )}

      {/* 全局 Toast 提示 */}
      {toast && (
        <div className="fixed bottom-4 right-4 z-50 max-w-md px-3.5 py-2 rounded-xl ku-popover text-xs pointer-events-none">
          {toast}
        </div>
      )}
    </div>
  );
};

export default App;
