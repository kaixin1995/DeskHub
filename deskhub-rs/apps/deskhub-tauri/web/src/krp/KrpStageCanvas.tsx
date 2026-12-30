import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertTriangle,
  Camera,
  ChevronDown,
  ClipboardCopy,
  ExternalLink,
  KeyRound,
  Keyboard,
  Lock,
  Maximize,
  Monitor,
  MonitorUp,
  MousePointer2,
  Power,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  Terminal,
  Trash2,
  Volume2,
  VolumeX,
  WifiOff,
  X,
} from "lucide-react";
import {
  HardwareH264StreamDecoder,
  LIVE_H264_PACKET_MAGIC,
  LIVE_TILE_PATCH_MAGIC,
  probeWebCodecsH264,
  reconstructYuv444RgbaCpu,
  type DualYuv444Planes,
} from "./h264Decoder";
import { RemoteAudioStreamPlayer, isRemoteAudioPacket } from "./remoteAudioPlayer";
import {
  keyboardEventLockFlags,
  keyboardEventModifiersMask,
  normalizeModifiersForKeyUp,
  reconcileStaleHeldModifiers,
  resolveKeyboardEventHid,
} from "./hidKeyMap";
import {
  DEFAULT_STAGE_VIEWPORT_STATE,
  computeStageViewportMetrics,
  type StageScaleMode,
  type StageViewportState,
} from "./stageViewportEngine";
import type {
  KrpDisplayModesView,
  KrpFrameWsEndpoint,
  KrpInputDiagnosticsView,
  KrpTargetView,
  RemoteSessionState,
} from "../types";

const OP_INPUT_HID_KEY = 0x02;
const OP_INPUT_TEXT_COMMIT = 0x04;
const OP_INPUT_POINTER_MOUSE = 0x06;
const OP_INPUT_WHEEL_SCROLL = 0x07;
const OP_CURSOR_SHAPE_SYNC = 0x08;
const OP_INPUT_RELEASE_ALL = 0x0a;
const OP_VIDEO_ACK = 0x11;

type CursorDisplayMode = "controller" | "remote";

const CURSOR_KIND_CSS_MAP: readonly string[] = [
  "default",
  "pointer",
  "text",
  "crosshair",
  "grab",
  "grabbing",
  "ew-resize",
  "ns-resize",
  "nwse-resize",
  "nesw-resize",
  "not-allowed",
  "wait",
  "none",
  "none",
  "progress",
];

/**
 * 将远端 `OP_CURSOR_SHAPE_SYNC` 映射为有效 CSS 光标：
 * - `controller`（默认，本地跟随零延迟光标）：绝不返回 `"none"`，避免被控端无物理鼠标/WGC/UIPI 时光标彻底消失；
 * - `remote`（远端画面内嵌光标）：仅当远端明确确认 `shape === 13 (EmbeddedInVideo)` 时隐藏本地指针。
 */
function resolveEffectiveCursorCss(
  shape: number,
  visible: boolean,
  mode: CursorDisplayMode
): string {
  if (mode === "remote") {
    if (shape === 13) return "none";
    if (!visible || shape === 12) return "default";
    return CURSOR_KIND_CSS_MAP[shape] ?? "default";
  }
  if (shape === 13 || shape === 12 || !visible) return "default";
  return CURSOR_KIND_CSS_MAP[shape] ?? "default";
}

function isEditableLocalElement(target: EventTarget | null, imeEl: HTMLElement | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (imeEl && target === imeEl) return false;
  const tag = target.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  if (target.isContentEditable) return true;
  return Boolean(target.closest("input, textarea, select, [contenteditable='true']"));
}

// 复用零分配高频输入/ACK 缓冲（避免 120Hz+ 鼠标与帧回报产生 GC 抖动）
const reusablePtrBuf = new ArrayBuffer(11);
const reusablePtrU8 = new Uint8Array(reusablePtrBuf);
const reusablePtrDv = new DataView(reusablePtrBuf);
const reusableWheelBuf = new ArrayBuffer(10);
const reusableWheelU8 = new Uint8Array(reusableWheelBuf);
const reusableWheelDv = new DataView(reusableWheelBuf);
const reusableAckBuf = new ArrayBuffer(12);
const reusableAckU8 = new Uint8Array(reusableAckBuf);
const reusableAckU8Short = new Uint8Array(reusableAckBuf, 0, 8);
const reusableAckDv = new DataView(reusableAckBuf);
const reusableReleaseAll = new Uint8Array([OP_INPUT_RELEASE_ALL]);

function encodeHidKeyPacket(
  usage: number,
  pressed: boolean,
  modifiers: number,
  lockFlags: number
): Uint8Array {
  const cleanLocks = lockFlags & 0xff;
  const buf = new Uint8Array(cleanLocks !== 0 ? 6 : 5);
  const dv = new DataView(buf.buffer);
  buf[0] = OP_INPUT_HID_KEY;
  dv.setUint16(1, usage & 0xffff, true);
  buf[3] = pressed ? 1 : 0;
  buf[4] = modifiers & 0xff;
  if (cleanLocks !== 0) {
    buf[5] = cleanLocks;
  }
  return buf;
}

/** 严格对齐上游 `kuku-proto::KrpInputPacket::PointerMouse`：绝对模式使用 `0..65535` 的 Int32 LE 归一化坐标。 */
function encodePointerMousePacket(
  relative: boolean,
  buttons: number,
  xOrDx: number,
  yOrDy: number
): Uint8Array {
  reusablePtrDv.setUint8(0, OP_INPUT_POINTER_MOUSE);
  reusablePtrDv.setUint8(1, relative ? 1 : 0);
  reusablePtrDv.setUint8(2, buttons & 0xff);
  reusablePtrDv.setInt32(3, xOrDx | 0, true);
  reusablePtrDv.setInt32(7, yOrDy | 0, true);
  return reusablePtrU8;
}

function encodeWheelPacket(dx: number, dy: number, lineUnits = false): Uint8Array {
  reusableWheelDv.setUint8(0, OP_INPUT_WHEEL_SCROLL);
  reusableWheelDv.setUint8(1, lineUnits ? 1 : 0);
  reusableWheelDv.setFloat32(2, dx, true);
  reusableWheelDv.setFloat32(6, dy, true);
  return reusableWheelU8;
}

const utf8Encoder = new TextEncoder();

function encodeTextCommitPacket(text: string): Uint8Array {
  // 按 Unicode 码点安全截断到 65535 字节内，防止截断多字节中文产生非法 UTF-8
  let safe = text;
  let encoded = utf8Encoder.encode(safe);
  while (encoded.length > 65535 && safe.length > 0) {
    safe = safe.slice(0, Math.floor(safe.length * 0.8));
    encoded = utf8Encoder.encode(safe);
  }
  const len = encoded.length;
  const buf = new Uint8Array(3 + len);
  const dv = new DataView(buf.buffer);
  buf[0] = OP_INPUT_TEXT_COMMIT;
  dv.setUint16(1, len, true);
  buf.set(encoded, 3);
  return buf;
}

function encodeVideoAckPacket(
  ackedSeq: number,
  requestKeyframe: boolean,
  renderDelayMs: number,
  rxKbps = 0,
  jitterMs = 0
): Uint8Array {
  reusableAckDv.setUint8(0, OP_VIDEO_ACK);
  reusableAckDv.setUint32(1, ackedSeq >>> 0, true);
  reusableAckDv.setUint8(5, requestKeyframe ? 0x01 : 0x00);
  reusableAckDv.setUint16(6, Math.min(65535, Math.max(0, Math.round(renderDelayMs))), true);
  if (!requestKeyframe && (rxKbps > 0 || jitterMs > 0)) {
    reusableAckDv.setUint16(8, Math.min(65535, Math.max(0, Math.round(rxKbps / 8))), true);
    reusableAckDv.setUint16(10, Math.min(65535, Math.max(0, Math.round(jitterMs))), true);
    return reusableAckU8;
  }
  return reusableAckU8Short;
}

const QUALITY_OPTIONS: ReadonlyArray<{ id: string; label: string }> = [
  { id: "auto", label: "动态平衡" },
  { id: "720p", label: "720P" },
  { id: "1080p", label: "1080P" },
  { id: "2k", label: "2K" },
  { id: "4k", label: "4K" },
  { id: "original", label: "原画" },
];

const FPS_OPTIONS: readonly number[] = [30, 60, 90, 120, 144];

interface Props {
  sessionId: string;
  title: string;
  sessionState?: RemoteSessionState;
  statusMessage?: string | null;
  endpoint: KrpFrameWsEndpoint;
  visible: boolean;
  /** 多分屏场景下区分当前聚焦窗格（默认随 `visible`），防止多 KRP 分屏同时响应键盘。 */
  active?: boolean;
  fullscreen?: boolean;
  /** 顶部标题栏控制槽位（仅非全屏且为当前活动会话时传入；全屏下不显示） */
  controlSlotEl?: HTMLDivElement | null;
  onReconnect?: () => void;
  onDisconnect?: () => void;
  onDetach?: () => void;
  onToggleFullscreen?: () => void;
  onNotify?: (msg: string) => void;
}

/**
 * KuKu Remote (KRP) 远程桌面舞台（借鉴 KuKu Remote 停靠顶栏 + 控制中心浮层设计）：
 * - 精准 3 层视口映射（彻底消除 `object-contain` 黑边鼠标偏移）；
 * - WebCodecs H.264/HEVC 硬解 + Dual-YUV444 BT.709 原彩 + 裸 RGBA 软帧兜底；
 * - 完整 `OP_VIDEO_ACK` QoS/FEC 回报 + 切回标签/丢帧秒级拉取 IDR 关键帧；
 * - 本地零延迟光标形态实时同步（默认不隐藏本地指针）+ 可选远端内嵌光标模式；
 * - 全局 USB HID 键盘直通（彻底修复中文输入法吞键）+ `frame_ws` 断线自动 Tauri IPC 键鼠兜底；
 * - 实时监听 `InputAckStatus` 与宿主权限提示，权限/UIPI 受阻时立即给出可操作诊断提示。
 */
export const KrpStageCanvas: React.FC<Props> = ({
  sessionId,
  title,
  sessionState = "Connected",
  statusMessage,
  endpoint,
  visible,
  active,
  fullscreen = false,
  controlSlotEl = null,
  onReconnect,
  onDisconnect,
  onDetach,
  onNotify,
}) => {
  const effectiveActive = active ?? visible;
  const controlWrapRef = useRef<HTMLDivElement>(null);
  const stageBoxRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const imeInputRef = useRef<HTMLTextAreaElement>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const decoderRef = useRef<HardwareH264StreamDecoder | null>(null);
  const audioRef = useRef<RemoteAudioStreamPlayer | null>(null);
  const yuvRgbaScratchRef = useRef<Uint8ClampedArray<ArrayBuffer> | null>(null);
  const yuvImageDataRef = useRef<ImageData | null>(null);
  const buttonsRef = useRef<number>(0);
  const heldCodesRef = useRef<Map<string, number>>(new Map());
  const pendingMoveRef = useRef<{ x: number; y: number } | null>(null);
  const moveRafRef = useRef<number | null>(null);
  const activePointerIdRef = useRef<number | null>(null);
  const lastHoverSendAtRef = useRef(0);
  const pointerHoverIpcBusyRef = useRef(false);
  const composingRef = useRef(false);
  const lastCommittedRef = useRef<{ text: string; at: number }>({ text: "", at: 0 });
  const altPanUsedRef = useRef(false);
  const consumedInitialTicketRef = useRef<string | null>(null);
  const visibleRef = useRef(visible);
  const activeRef = useRef(effectiveActive);
  const prevVisibleRef = useRef(visible);
  const sessionStateRef = useRef(sessionState);
  const lastAckSeqRef = useRef(0);
  const lastAutoClipAtRef = useRef(0);
  const framesCounterRef = useRef(0);
  const panDragRef = useRef<{ startX: number; startY: number; origX: number; origY: number } | null>(null);
  const lastRemoteCursorRef = useRef<{ shape: number; visible: boolean }>({ shape: 0, visible: true });
  const diagNudgeTimerRef = useRef<number | null>(null);
  const onNotifyRef = useRef(onNotify);
  onNotifyRef.current = onNotify;

  visibleRef.current = visible;
  activeRef.current = effectiveActive;
  sessionStateRef.current = sessionState;

  const [wsStatus, setWsStatus] = useState<"connecting" | "live" | "closed">("connecting");
  const [muted, setMuted] = useState(!endpoint.enableAudio);
  const mutedRef = useRef(muted);
  mutedRef.current = muted;
  const [quality, setQuality] = useState(endpoint.initialQuality || "auto");
  const [fpsCap, setFpsCap] = useState(endpoint.targetFps || 60);
  const fpsCapRef = useRef(fpsCap);
  fpsCapRef.current = fpsCap;
  const [yuv444, setYuv444] = useState(Boolean(endpoint.preferYuv444));
  const [liveYuv444, setLiveYuv444] = useState(false);
  const [autoClipboard, setAutoClipboard] = useState(true);
  const autoClipboardRef = useRef(autoClipboard);
  autoClipboardRef.current = autoClipboard;
  const [cursorMode, setCursorMode] = useState<CursorDisplayMode>(() =>
    endpoint.cursorCapture ? "remote" : "controller"
  );
  const cursorModeRef = useRef<CursorDisplayMode>(cursorMode);
  cursorModeRef.current = cursorMode;
  const [imeBridgeEnabled, setImeBridgeEnabled] = useState(false);
  const imeBridgeRef = useRef(imeBridgeEnabled);
  imeBridgeRef.current = imeBridgeEnabled;
  const [inputDiag, setInputDiag] = useState<KrpInputDiagnosticsView | null>(null);
  const [dismissedWarningKey, setDismissedWarningKey] = useState<string | null>(null);
  const [showHudBadge, setShowHudBadge] = useState(false);
  const [controlOpen, setControlOpen] = useState(false);
  const controlOpenRef = useRef(controlOpen);
  controlOpenRef.current = controlOpen;
  const [controlTab, setControlTab] = useState<"video" | "display" | "input" | "shortcuts">("video");
  const [targets, setTargets] = useState<KrpTargetView[]>(endpoint.targets);
  const [activeTargetId, setActiveTargetId] = useState(endpoint.targetId);
  const [fitWindowRes, setFitWindowRes] = useState<boolean>(() => {
    try {
      const saved = window.localStorage.getItem("deskhub.krp.fitWindowRes");
      return saved === null ? true : saved !== "0";
    } catch {
      return true;
    }
  });
  const [resPermanent, setResPermanent] = useState(false);
  const [displayModes, setDisplayModes] = useState<KrpDisplayModesView | null>(null);
  const [displayModesLoading, setDisplayModesLoading] = useState(false);
  const [displayModesError, setDisplayModesError] = useState<string | null>(null);
  const [applyingRes, setApplyingRes] = useState(false);
  const [vddPreset, setVddPreset] = useState<"window" | "1080p" | "1440p" | "1600p" | "4k">("window");
  const [vddFps, setVddFps] = useState<60 | 120>(60);
  const [vddScale, setVddScale] = useState<number>(100);
  const [vddBusy, setVddBusy] = useState(false);
  const [autoRemoveVirtualOnClose, setAutoRemoveVirtualOnClose] = useState(true);
  const autoRemoveVirtualRef = useRef(autoRemoveVirtualOnClose);
  autoRemoveVirtualRef.current = autoRemoveVirtualOnClose;
  const createdVirtualIdsRef = useRef<Set<string>>(new Set());
  const lastFitAppliedRef = useRef<{ targetId: string; w: number; h: number; at: number }>({
    targetId: "",
    w: 0,
    h: 0,
    at: 0,
  });
  const fitErrorNotifiedRef = useRef<string | null>(null);
  const [cursorCss, setCursorCss] = useState("default");
  const [dpr, setDpr] = useState(() => (typeof window !== "undefined" ? window.devicePixelRatio || 1 : 1));
  const [resolution, setResolution] = useState<{ w: number; h: number }>(() => {
    const t = endpoint.targets.find((item) => item.id === endpoint.targetId) ?? endpoint.targets[0];
    return t && t.width > 0 && t.height > 0 ? { w: t.width, h: t.height } : { w: 0, h: 0 };
  });
  const [fpsNow, setFpsNow] = useState(0);
  const [stageSize, setStageSize] = useState<{ w: number; h: number }>({ w: 1280, h: 720 });
  const [viewportState, setViewportState] = useState<StageViewportState>(DEFAULT_STAGE_VIEWPORT_STATE);

  const fetchInputDiagnostics = useCallback(() => {
    if (sessionStateRef.current === "Disconnected" || sessionStateRef.current === "Failed") {
      return;
    }
    void invoke<KrpInputDiagnosticsView>("krp_get_input_diagnostics", { sessionId })
      .then((diag) => {
        setInputDiag(diag);
      })
      .catch(() => {});
  }, [sessionId]);

  const nudgeDiagnosticsSoon = useCallback(() => {
    if (diagNudgeTimerRef.current !== null) return;
    diagNudgeTimerRef.current = window.setTimeout(() => {
      diagNudgeTimerRef.current = null;
      fetchInputDiagnostics();
    }, 280);
  }, [fetchInputDiagnostics]);

  const cancelPendingHoverMove = useCallback(() => {
    pendingMoveRef.current = null;
    if (moveRafRef.current !== null) {
      cancelAnimationFrame(moveRafRef.current);
      moveRafRef.current = null;
    }
  }, []);

  const sendPointer = useCallback(
    (relative: boolean, buttons: number, xOrDx: number, yOrDy: number) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        if (!relative && buttons === 0 && ws.bufferedAmount > 131_072) return;
        ws.send(encodePointerMousePacket(relative, buttons, xOrDx, yOrDy));
        if (buttons !== 0) nudgeDiagnosticsSoon();
        return;
      }
      // `frame_ws` 尚未就绪或重连中时自动回退到 Tauri IPC（与官方 KuKu Remote `remote.ts` 一致）
      if (!relative && buttons === 0) {
        if (pointerHoverIpcBusyRef.current) return;
        pointerHoverIpcBusyRef.current = true;
        void invoke("krp_send_pointer", {
          sessionId,
          relative,
          buttons,
          xOrDx,
          yOrDy,
        })
          .catch(() => {})
          .finally(() => {
            pointerHoverIpcBusyRef.current = false;
          });
        return;
      }
      void invoke("krp_send_pointer", {
        sessionId,
        relative,
        buttons,
        xOrDx,
        yOrDy,
      })
        .then(() => nudgeDiagnosticsSoon())
        .catch(() => {});
    },
    [sessionId, nudgeDiagnosticsSoon]
  );

  const sendHidKey = useCallback(
    (usage: number, pressed: boolean, modifiers: number, lockFlags: number) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(encodeHidKeyPacket(usage, pressed, modifiers, lockFlags));
        if (pressed) nudgeDiagnosticsSoon();
        return;
      }
      void invoke("krp_send_hid_key", {
        sessionId,
        usbHidUsage: usage,
        pressed,
        modifiers,
        lockFlags: lockFlags || undefined,
      })
        .then(() => {
          if (pressed) nudgeDiagnosticsSoon();
        })
        .catch(() => {});
    },
    [sessionId, nudgeDiagnosticsSoon]
  );

  const sendWheel = useCallback(
    (dx: number, dy: number, lineUnits = false) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(encodeWheelPacket(dx, dy, lineUnits));
        return;
      }
      void invoke("krp_send_wheel", {
        sessionId,
        lineUnits,
        dx,
        dy,
      }).catch(() => {});
    },
    [sessionId]
  );

  const sendTextCommit = useCallback(
    (text: string) => {
      if (!text) return;
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(encodeTextCommitPacket(text));
        nudgeDiagnosticsSoon();
        return;
      }
      void invoke("krp_send_text_commit", { sessionId, text })
        .then(() => nudgeDiagnosticsSoon())
        .catch(() => {});
    },
    [sessionId, nudgeDiagnosticsSoon]
  );

  const releaseAllRemoteInputs = useCallback(() => {
    cancelPendingHoverMove();
    composingRef.current = false;
    altPanUsedRef.current = false;
    panDragRef.current = null;
    buttonsRef.current = 0;
    heldCodesRef.current.clear();
    activePointerIdRef.current = null;
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(reusableReleaseAll);
      return;
    }
    void invoke("krp_release_all_inputs", { sessionId }).catch(() => {});
  }, [cancelPendingHoverMove, sessionId]);

  const requestKeyframeNow = useCallback(() => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(encodeVideoAckPacket(lastAckSeqRef.current, true, 0));
      return;
    }
    void invoke("krp_request_keyframe", { sessionId }).catch(() => {});
  }, [sessionId]);

  const sendFrameAck = useCallback(
    (seq: number, decodeMs: number, rxKbps = 0, jitterMs = 0) => {
      lastAckSeqRef.current = seq;
      const ws = wsRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN || ws.bufferedAmount > 262_144) return;
      // 上游 `frame_ws` 将 0 视为未测得耗时，已渲染帧至少回传 1ms，并附带真实吞吐与抖动遥测供对端 QoS 决策
      ws.send(encodeVideoAckPacket(seq, false, Math.max(1, Math.round(decodeMs)), rxKbps, jitterMs));
    },
    []
  );

  const syncLocalClipboardSilent = useCallback(() => {
    const now = performance.now();
    if (now - lastAutoClipAtRef.current < 280) return;
    lastAutoClipAtRef.current = now;
    void invoke<boolean>("krp_push_local_clipboard", { sessionId }).catch(() => {});
  }, [sessionId]);

  // 默认聚焦非可编辑的 <canvas>（避免中文 Windows IME 劫持所有字母键为 keyCode=229）；
  // 仅当用户主动开启「本地中文输入法桥接 (IME)」时才聚焦 IME 代理输入域。
  const focusStageInput = useCallback(() => {
    if (imeBridgeRef.current) {
      imeInputRef.current?.focus({ preventScroll: true });
    } else {
      const cur = document.activeElement;
      if (cur instanceof HTMLElement && cur !== canvasRef.current && cur.tagName === "BUTTON") {
        cur.blur();
      }
      canvasRef.current?.focus({ preventScroll: true });
    }
    if (autoClipboardRef.current) {
      syncLocalClipboardSilent();
    }
  }, [syncLocalClipboardSilent]);

  // 切换到当前 KRP 标签或刚连接成功时自动夺回画布焦点；切走或失活时立即释放卡住按键
  useEffect(() => {
    if (visible && effectiveActive && !controlOpen && sessionState === "Connected") {
      const raf = requestAnimationFrame(() => {
        if (document.querySelector(".fixed.inset-0")) return;
        if (isEditableLocalElement(document.activeElement, imeInputRef.current)) return;
        focusStageInput();
      });
      return () => cancelAnimationFrame(raf);
    }
    if (!visible || !effectiveActive) {
      releaseAllRemoteInputs();
    }
  }, [visible, effectiveActive, controlOpen, sessionState, focusStageInput, releaseAllRemoteInputs]);

  // 重连或热迁移换票后重置目标列表、光标模式、默认画质与历史诊断警告状态
  useEffect(() => {
    setTargets(endpoint.targets);
    setActiveTargetId(endpoint.targetId);
    if (endpoint.initialQuality) {
      setQuality(endpoint.initialQuality);
    }
    const nextCursorMode: CursorDisplayMode = endpoint.cursorCapture ? "remote" : "controller";
    setCursorMode(nextCursorMode);
    cursorModeRef.current = nextCursorMode;
    setCursorCss(
      resolveEffectiveCursorCss(
        lastRemoteCursorRef.current.shape,
        lastRemoteCursorRef.current.visible,
        nextCursorMode
      )
    );
    setDisplayModes(null);
    setDisplayModesError(null);
    setInputDiag(null);
    setDismissedWarningKey(null);
    lastFitAppliedRef.current = { targetId: "", w: 0, h: 0, at: 0 };
    fitErrorNotifiedRef.current = null;
  }, [endpoint.ticket, endpoint.targetId, endpoint.cursorCapture, endpoint.targets]);

  // 组件卸载（关闭会话标签）时，若开启了「自动移除本次新建虚拟屏」，清理当前会话创建的虚拟显示器
  useEffect(() => {
    return () => {
      if (!autoRemoveVirtualRef.current || createdVirtualIdsRef.current.size === 0) return;
      const ids = Array.from(createdVirtualIdsRef.current);
      createdVirtualIdsRef.current.clear();
      for (const vid of ids) {
        void invoke("krp_remove_virtual_display", { sessionId, targetId: vid }).catch(() => {});
      }
    };
  }, [sessionId]);

  const loadDisplayModes = useCallback(
    async (targetIdOverride?: string) => {
      if (sessionStateRef.current === "Disconnected" || sessionStateRef.current === "Failed") {
        return;
      }
      const tid = targetIdOverride ?? activeTargetId;
      setDisplayModesLoading(true);
      setDisplayModesError(null);
      try {
        const res = await invoke<KrpDisplayModesView>("krp_list_display_modes", {
          sessionId,
          targetId: tid,
        });
        setDisplayModes(res);
      } catch (e) {
        setDisplayModesError(String(e));
      } finally {
        setDisplayModesLoading(false);
      }
    },
    [sessionId, activeTargetId]
  );

  // 打开「控制中心 → 显示/虚拟屏」或切换目标显示器时自动刷新被控端 OS 分辨率与缩放列表
  useEffect(() => {
    if (controlOpen && controlTab === "display" && sessionState === "Connected") {
      void loadDisplayModes(activeTargetId);
    }
  }, [controlOpen, controlTab, activeTargetId, sessionState, loadDisplayModes]);

  // 进入全屏或切离当前活动标签时自动收起控制中心
  useEffect(() => {
    if (fullscreen || !controlSlotEl) {
      setControlOpen(false);
    }
  }, [fullscreen, controlSlotEl]);

  // Esc 或点击外部区域关闭控制中心弹层
  useEffect(() => {
    if (!controlOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setControlOpen(false);
    };
    const onPointerDown = (e: MouseEvent) => {
      if (controlWrapRef.current && !controlWrapRef.current.contains(e.target as Node)) {
        setControlOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("mousedown", onPointerDown, true);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("mousedown", onPointerDown, true);
    };
  }, [controlOpen]);

  // 进入/退出全屏时立即清空上次自适应缓存，确保动态全屏第一时间重算远端分辨率
  useEffect(() => {
    lastFitAppliedRef.current = { targetId: "", w: 0, h: 0, at: 0 };
    fitErrorNotifiedRef.current = null;
  }, [fullscreen]);

  const computeTargetFitDims = useCallback(
    (boxW: number, boxH: number, pixelRatio: number, isFs: boolean) => {
      let rawW = boxW * pixelRatio;
      let rawH = boxH * pixelRatio;
      if (isFs && typeof window !== "undefined") {
        const winW = window.innerWidth || boxW;
        const scrW = window.screen?.width || 0;
        const scrH = window.screen?.height || 0;
        // 仅当 window.screen 与当前全屏画布同屏一致（误差 <= 64px）时对齐原生屏幕像素，防止多屏不同分辨率切换瞬间误取主屏尺寸
        if (
          scrW > 0 &&
          scrH > 0 &&
          boxW >= winW * 0.85 &&
          Math.abs(boxW - scrW) <= 64 &&
          Math.abs(boxH - scrH) <= 64
        ) {
          rawW = scrW * pixelRatio;
          rawH = scrH * pixelRatio;
        }
      }
      const reqW = Math.min(3840, Math.max(800, Math.round(rawW) & ~1));
      const reqH = Math.min(2160, Math.max(600, Math.round(rawH) & ~1));
      return { reqW, reqH };
    },
    []
  );

  // 窗口/全屏自适应分辨率（Fit Window）：动态全屏两段收敛 + 物理显示器自动回退最接近兼容模式（消除黑边）
  useEffect(() => {
    if (
      !fitWindowRes ||
      !visible ||
      sessionState !== "Connected" ||
      stageSize.w < 320 ||
      stageSize.h < 240
    ) {
      return;
    }
    const { reqW, reqH } = computeTargetFitDims(stageSize.w, stageSize.h, dpr, fullscreen);
    const deadband = fullscreen ? 4 : 12;
    const prev = lastFitAppliedRef.current;
    if (
      prev.targetId === activeTargetId &&
      Math.abs(prev.w - reqW) < deadband &&
      Math.abs(prev.h - reqH) < deadband
    ) {
      return;
    }
    const now = performance.now();
    const isInitialFit = prev.targetId !== activeTargetId;
    const waitMs = fullscreen
      ? 180
      : isInitialFit
      ? 120
      : now - prev.at < 900
      ? 680
      : 300;
    let cancelled = false;
    let settleTimer: number | null = null;

    const applyBestMode = async (targetW: number, targetH: number) => {
      if (cancelled || sessionStateRef.current !== "Connected") return;
      lastFitAppliedRef.current = {
        targetId: activeTargetId,
        w: targetW,
        h: targetH,
        at: performance.now(),
      };
      const activeTarget = targets.find((t) => t.id === activeTargetId);
      const isVirtual = Boolean(activeTarget?.isVirtual);

      // 物理显示器禁止直接盲试非标准窗口像素（如 1876×996 会触发 code=-1 报错弹窗）：
      // 先查询 EDID 兼容模式列表，择优切换；若物理屏不支持切换则静默保持原生分辨率（由舞台引擎无损缩放适配）！
      if (!isVirtual) {
        try {
          const dm = await invoke<KrpDisplayModesView>("krp_list_display_modes", {
            sessionId,
            targetId: activeTargetId,
          });
          if (cancelled) return;
          setDisplayModes(dm);
          const reqRatio = targetW / Math.max(1, targetH);
          const reqArea = targetW * targetH;
          let bestMode: (typeof dm.modes)[number] | null = null;
          let bestScore = Number.POSITIVE_INFINITY;
          for (const m of dm.modes) {
            if (m.width < 800 || m.height < 600) continue;
            const ratioDiff = Math.abs(m.width / m.height - reqRatio);
            const areaDiff = Math.abs(Math.log((m.width * m.height) / Math.max(1, reqArea)));
            const score = ratioDiff * 5 + areaDiff;
            if (score < bestScore) {
              bestScore = score;
              bestMode = m;
            }
          }
          if (bestMode) {
            const needSwitch =
              Math.abs(bestMode.width - dm.currentWidth) >= deadband ||
              Math.abs(bestMode.height - dm.currentHeight) >= deadband;
            if (needSwitch) {
              await invoke<string>("krp_set_display_resolution", {
                sessionId,
                targetId: activeTargetId,
                width: bestMode.width,
                height: bestMode.height,
                hiDpi: bestMode.hasHiDpi && dpr > 1.35 ? true : null,
                permanent: false,
                scalePercent: null,
              });
              if (cancelled) return;
              decoderRef.current?.resetForResubscribe();
              requestKeyframeNow();
              void invoke<KrpTargetView[]>("krp_refresh_targets", { sessionId })
                .then((fresh) => {
                  if (!cancelled && fresh.length > 0) setTargets(fresh);
                })
                .catch(() => {});
              if (controlOpenRef.current) {
                void loadDisplayModes(activeTargetId);
              }
            }
          }
        } catch {
          // 物理屏不支持或驱动拒绝分辨率变更时静默留在当前原生分辨率，绝不弹窗或重置视频流！
        }
        fitErrorNotifiedRef.current = null;
        return;
      }

      // 虚拟显示器（MttVDD）：支持任意自定义分辨率动态无缝贴合窗口/全屏
      try {
        await invoke<string>("krp_set_display_resolution", {
          sessionId,
          targetId: activeTargetId,
          width: targetW,
          height: targetH,
          hiDpi: dpr > 1.35 ? true : null,
          permanent: false,
          scalePercent: null,
        });
        if (cancelled) return;
        fitErrorNotifiedRef.current = null;
        decoderRef.current?.resetForResubscribe();
        requestKeyframeNow();
        void invoke<KrpTargetView[]>("krp_refresh_targets", { sessionId })
          .then((fresh) => {
            if (!cancelled && fresh.length > 0) setTargets(fresh);
          })
          .catch(() => {});
        if (controlOpenRef.current) {
          void loadDisplayModes(activeTargetId);
        }
      } catch {
        // 虚拟屏切换瞬时繁忙时静默等待下次收敛，避免中断当前解码流
      }
    };

    const timer = window.setTimeout(() => {
      void applyBestMode(reqW, reqH).then(() => {
        // 全屏过渡动画在 Windows 上可能延迟 300ms 才稳定最终尺寸：再做一次静默校验
        if (!cancelled && fullscreen && stageBoxRef.current) {
          settleTimer = window.setTimeout(() => {
            if (cancelled || !stageBoxRef.current) return;
            const rect = stageBoxRef.current.getBoundingClientRect();
            const settled = computeTargetFitDims(rect.width, rect.height, window.devicePixelRatio || dpr, true);
            if (
              Math.abs(settled.reqW - lastFitAppliedRef.current.w) >= 4 ||
              Math.abs(settled.reqH - lastFitAppliedRef.current.h) >= 4
            ) {
              void applyBestMode(settled.reqW, settled.reqH);
            }
          }, 420);
        }
      });
    }, waitMs);

    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      if (settleTimer !== null) window.clearTimeout(settleTimer);
    };
  }, [
    fitWindowRes,
    visible,
    fullscreen,
    sessionState,
    stageSize.w,
    stageSize.h,
    dpr,
    activeTargetId,
    targets,
    sessionId,
    computeTargetFitDims,
    requestKeyframeNow,
    loadDisplayModes,
  ]);

  // 定期采样输入回执与光标/权限诊断（仅当前可见会话，失活 0 轮询）
  useEffect(() => {
    if (!visible || sessionState === "Disconnected" || sessionState === "Failed") {
      return;
    }
    fetchInputDiagnostics();
    const timer = window.setInterval(fetchInputDiagnostics, 1500);
    return () => {
      window.clearInterval(timer);
      if (diagNudgeTimerRef.current !== null) {
        window.clearTimeout(diagNudgeTimerRef.current);
        diagNudgeTimerRef.current = null;
      }
    };
  }, [visible, sessionState, fetchInputDiagnostics]);

  // 监听跨 DPI 显示器拖拽导致的 DPR 变化
  useEffect(() => {
    const onResize = () => {
      const next = window.devicePixelRatio || 1;
      setDpr((prev) => (prev === next ? prev : next));
    };
    window.addEventListener("resize", onResize);
    const mq = window.matchMedia?.(`(resolution: ${dpr}dppx)`);
    mq?.addEventListener?.("change", onResize);
    return () => {
      window.removeEventListener("resize", onResize);
      mq?.removeEventListener?.("change", onResize);
    };
  }, [dpr]);

  // 监测舞台容器实际 CSS 尺寸（驱动 StageViewportEngine 精准像素对齐与无偏移坐标映射）
  useEffect(() => {
    const el = stageBoxRef.current;
    if (!el) return;
    const update = () => {
      const rect = el.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) {
        setStageSize({ w: rect.width, h: rect.height });
      }
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // 切回隐藏的 KRP 标签时立即重置解码器并申请 IDR 关键帧，防止丢弃中间 P 帧后画面定格/花屏
  useEffect(() => {
    if (!prevVisibleRef.current && visible) {
      decoderRef.current?.resetForResubscribe();
      requestKeyframeNow();
    }
    prevVisibleRef.current = visible;
  }, [visible, requestKeyframeNow]);

  // 窗口重新激活同步剪贴板；窗口失焦或标签隐藏时立即释放远端全部修饰键/鼠标键
  useEffect(() => {
    const onWinFocus = () => {
      if (visibleRef.current && activeRef.current && autoClipboardRef.current) {
        syncLocalClipboardSilent();
      }
    };
    const onWinBlur = () => {
      if (heldCodesRef.current.size > 0 || buttonsRef.current !== 0 || panDragRef.current) {
        releaseAllRemoteInputs();
      }
    };
    const onVisChange = () => {
      if (document.hidden) {
        releaseAllRemoteInputs();
      }
    };
    window.addEventListener("focus", onWinFocus);
    window.addEventListener("blur", onWinBlur);
    document.addEventListener("visibilitychange", onVisChange);
    return () => {
      window.removeEventListener("focus", onWinFocus);
      window.removeEventListener("blur", onWinBlur);
      document.removeEventListener("visibilitychange", onVisChange);
    };
  }, [syncLocalClipboardSilent, releaseAllRemoteInputs]);

  // 全局 pointerup 兜底，防止鼠标拖出画布或未获得 pointer capture 时按键卡住
  useEffect(() => {
    const onGlobalPointerUp = (e: PointerEvent) => {
      if (panDragRef.current) {
        panDragRef.current = null;
      }
      if (buttonsRef.current !== 0) {
        const mask = mouseButtonMask(e.button);
        const nextButtons = (buttonsRef.current & ~mask) & (e.buttons & 0x1f);
        if (nextButtons !== buttonsRef.current) {
          cancelPendingHoverMove();
          buttonsRef.current = nextButtons;
          const canvas = canvasRef.current;
          if (canvas) {
            const rect = canvas.getBoundingClientRect();
            const nx = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
            const ny = Math.max(0, Math.min(1, (e.clientY - rect.top) / Math.max(1, rect.height)));
            sendPointer(false, buttonsRef.current, Math.round(nx * 65535), Math.round(ny * 65535));
          }
        }
      }
    };
    window.addEventListener("pointerup", onGlobalPointerUp);
    return () => {
      window.removeEventListener("pointerup", onGlobalPointerUp);
      cancelPendingHoverMove();
    };
  }, [sendPointer, cancelPendingHoverMove]);

  // 全局键盘直通捕获（对齐官方 KuKu Remote `App.tsx`：不依赖隐藏 textarea，中文输入法开启时仍直通 USB HID 扫描码）
  useEffect(() => {
    const dispatchKey = (e: KeyboardEvent, pressed: boolean) => {
      if (!visibleRef.current || !activeRef.current || controlOpenRef.current) return;
      if (sessionStateRef.current === "Disconnected" || sessionStateRef.current === "Failed") {
        return;
      }
      // 有 DeskHub 全局弹窗打开时绝不拦截键盘
      if (document.querySelector(".fixed.inset-0")) return;
      // 本地输入框（搜索框/设置表单/下拉框）正常输入，仅允许自身的 IME 桥接域穿透
      if (isEditableLocalElement(e.target, imeBridgeRef.current ? imeInputRef.current : null)) {
        return;
      }
      // 仅在显式开启「本地中文输入法桥接 (IME)」时才让出给 IME 组词；
      // 默认 HID 直通模式下绝不因 `key === "Process"` / `keyCode === 229` 吞掉按键！
      if (
        imeBridgeRef.current &&
        (composingRef.current || e.isComposing || e.key === "Process" || e.keyCode === 229)
      ) {
        return;
      }
      // 保留裸 F11 与 Ctrl+Alt+Shift+F 给宿主 DeskHub 切换全屏；Ctrl/Shift/Alt+F11 正常透传远端
      if (
        (e.code === "F11" && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) ||
        (e.code === "KeyF" && e.ctrlKey && e.altKey && e.shiftKey && !e.metaKey)
      ) {
        return;
      }
      // 若刚使用 Alt+左键平移画布，吞掉随后的 Alt 抬起以防远端菜单栏意外激活
      if (!pressed && altPanUsedRef.current && (e.code === "AltLeft" || e.code === "AltRight")) {
        altPanUsedRef.current = false;
        e.preventDefault();
        e.stopPropagation();
        return;
      }

      const resolved = resolveKeyboardEventHid(e);
      if (!resolved) return;
      e.preventDefault();
      e.stopPropagation();

      // 清理 Alt+Tab 等切窗遗留的幽灵修饰键，避免远端一直卡住 Ctrl/Alt/Shift
      if (pressed) {
        const stale = reconcileStaleHeldModifiers(
          heldCodesRef.current,
          {
            ctrl: e.ctrlKey,
            shift: e.shiftKey,
            alt: e.altKey,
            meta: e.metaKey,
          },
          { exemptCode: resolved.code }
        );
        for (const staleUsage of stale) {
          sendHidKey(staleUsage, false, 0, 0);
        }
      }

      let mods = keyboardEventModifiersMask(e);
      const locks = keyboardEventLockFlags(e);
      if (pressed) {
        heldCodesRef.current.set(resolved.code, resolved.usage);
      } else {
        heldCodesRef.current.delete(resolved.code);
        mods = normalizeModifiersForKeyUp(mods, resolved.code, heldCodesRef.current);
      }

      // 在发送 Ctrl+V 给远端前先完成一次本地原生剪贴板推送（限时 250ms，消除粘贴竞态）
      if (
        pressed &&
        autoClipboardRef.current &&
        (e.ctrlKey || e.metaKey) &&
        !e.altKey &&
        !e.shiftKey &&
        resolved.code === "KeyV"
      ) {
        const usage = resolved.usage;
        const code = resolved.code;
        lastAutoClipAtRef.current = performance.now();
        void Promise.race([
          invoke<boolean>("krp_push_local_clipboard", { sessionId }).catch(() => false),
          new Promise<void>((resolve) => window.setTimeout(resolve, 250)),
        ]).finally(() => {
          const ctrlStillHeld =
            heldCodesRef.current.has("ControlLeft") ||
            heldCodesRef.current.has("ControlRight") ||
            heldCodesRef.current.has("MetaLeft") ||
            heldCodesRef.current.has("MetaRight");
          const vStillHeld = heldCodesRef.current.has(code);
          if (!ctrlStillHeld) {
            const ctrlUsage = e.metaKey ? 0xe3 : 0xe0;
            sendHidKey(ctrlUsage, true, mods, locks);
            sendHidKey(usage, true, mods, locks);
            sendHidKey(usage, false, mods, locks);
            sendHidKey(ctrlUsage, false, 0, locks);
          } else if (!vStillHeld) {
            sendHidKey(usage, true, mods, locks);
            sendHidKey(usage, false, mods, locks);
          } else {
            sendHidKey(usage, true, mods, locks);
          }
        });
        return;
      }

      sendHidKey(resolved.usage, pressed, mods, locks);
    };

    const onKeyDown = (e: KeyboardEvent) => dispatchKey(e, true);
    const onKeyUp = (e: KeyboardEvent) => dispatchKey(e, false);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("keyup", onKeyUp, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("keyup", onKeyUp, true);
    };
  }, [sessionId, sendHidKey]);

  // 原生非 passive wheel 监听：正确处理 DOM_DELTA_LINE / DOM_DELTA_PAGE 与像素钳制，禁止页面误滚
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const onNativeWheel = (e: WheelEvent) => {
      e.preventDefault();
      if (e.deltaMode === WheelEvent.DOM_DELTA_LINE) {
        const dx = Math.max(-12, Math.min(12, -e.deltaX));
        const dy = Math.max(-12, Math.min(12, -e.deltaY));
        sendWheel(dx, dy, true);
      } else {
        const scale = e.deltaMode === WheelEvent.DOM_DELTA_PAGE ? 240 : 1;
        const dx = Math.max(-420, Math.min(420, -e.deltaX * scale));
        const dy = Math.max(-420, Math.min(420, -e.deltaY * scale));
        sendWheel(dx, dy, false);
      }
    };
    canvas.addEventListener("wheel", onNativeWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onNativeWheel);
  }, [sendWheel]);

  const metrics = useMemo(() => {
    const frameW = resolution.w > 0 ? resolution.w : 1920;
    const frameH = resolution.h > 0 ? resolution.h : 1080;
    return computeStageViewportMetrics({
      displayWidth: stageSize.w,
      displayHeight: stageSize.h,
      frameWidth: frameW,
      frameHeight: frameH,
      dpr,
      state: viewportState,
    });
  }, [stageSize.w, stageSize.h, resolution.w, resolution.h, dpr, viewportState]);

  // 连接 frame_ws 二进制音视频+光标+输入全双工通道（含 WebCodecs 能力探测、RGBA 真回退与一次性票据断线续签）
  useEffect(() => {
    if (!endpoint.wsUrl) {
      setWsStatus("live");
      return;
    }
    let disposed = false;
    let rgbaFallbackTriggered = false;
    let renderedFramesTotal = 0;
    let wsOpenedAtMs = 0;
    let zeroFrameKfRequested = false;
    let reconnectTimer: number | null = null;
    let retryCount = 0;
    const canvas = canvasRef.current;
    if (!canvas) return;
    const ctx =
      canvas.getContext("2d", { alpha: false, desynchronized: true }) ??
      canvas.getContext("2d", { alpha: false });

    // rAF 合并渲染最新帧：同 VSync 周期内到达多帧时立即丢弃旧 VideoFrame（防止 D3D11 纹理句柄泄漏并消除掉帧卡顿）
    let pendingVideoFrame: { frame: VideoFrame; width: number; height: number } | null = null;
    let pendingYuv444: { planes: DualYuv444Planes; width: number; height: number } | null = null;
    let drawRafId: number | null = null;

    // 实时接收带宽 (rxKbps) 与包到达抖动 (jitterMs) 遥测，填充 12 字节 OP_VIDEO_ACK
    let rxWindowStartMs = performance.now();
    let rxWindowBytes = 0;
    let liveRxKbps = 0;
    let prevPacketAtMs = 0;
    let jitterEwmaMs = 0;

    // ACK 微任务合并：同批解码多帧时只回报最新 seq，避免回程 WebSocket 拥堵
    let pendingAckSeq = 0;
    let pendingAckDecodeMs = 1;
    let ackFlushScheduled = false;
    const flushCoalescedAck = () => {
      ackFlushScheduled = false;
      if (disposed || pendingAckSeq === 0) return;
      const seq = pendingAckSeq;
      const dms = pendingAckDecodeMs;
      pendingAckSeq = 0;
      sendFrameAck(seq, dms, liveRxKbps, jitterEwmaMs);
    };

    const ensureCanvasSize = (w: number, h: number) => {
      if (canvas.width !== w || canvas.height !== h) {
        canvas.width = w;
        canvas.height = h;
        setResolution({ w, h });
      }
    };

    const scheduleDrawLatest = () => {
      if (drawRafId !== null || disposed) return;
      drawRafId = requestAnimationFrame(() => {
        drawRafId = null;
        if (disposed || !ctx) {
          if (pendingVideoFrame) {
            try {
              pendingVideoFrame.frame.close();
            } catch {}
            pendingVideoFrame = null;
          }
          pendingYuv444 = null;
          return;
        }
        if (pendingVideoFrame) {
          const item = pendingVideoFrame;
          pendingVideoFrame = null;
          try {
            if (visibleRef.current) {
              ensureCanvasSize(item.width, item.height);
              ctx.drawImage(item.frame, 0, 0, item.width, item.height);
              framesCounterRef.current += 1;
              renderedFramesTotal += 1;
            }
          } finally {
            try {
              item.frame.close();
            } catch {}
          }
        } else if (pendingYuv444) {
          const item = pendingYuv444;
          pendingYuv444 = null;
          if (visibleRef.current) {
            try {
              const needed = item.width * item.height * 4;
              let buf = yuvRgbaScratchRef.current;
              let img = yuvImageDataRef.current;
              if (
                !buf ||
                buf.length !== needed ||
                !img ||
                img.width !== item.width ||
                img.height !== item.height
              ) {
                const ab = new ArrayBuffer(needed);
                buf = new Uint8ClampedArray(ab);
                img = new ImageData(buf, item.width, item.height);
                yuvRgbaScratchRef.current = buf;
                yuvImageDataRef.current = img;
              }
              reconstructYuv444RgbaCpu(item.width, item.height, item.planes.main, item.planes.aux, buf);
              ensureCanvasSize(item.width, item.height);
              ctx.putImageData(img, 0, 0);
              framesCounterRef.current += 1;
              renderedFramesTotal += 1;
            } catch {
              requestKeyframeNow();
            }
          }
        }
      });
    };

    const triggerRgbaFallback = (reason: string) => {
      if (disposed || rgbaFallbackTriggered) return;
      rgbaFallbackTriggered = true;
      decoderRef.current?.dispose();
      decoderRef.current = null;
      setLiveYuv444(false);
      onNotifyRef.current?.(reason);
      void invoke("krp_subscribe_rgba_fallback", { sessionId }).catch(() => {});
    };

    const audio = new RemoteAudioStreamPlayer(!mutedRef.current && visibleRef.current);
    audioRef.current = audio;

    const resolveWsUrl = (rawUrl: string): string => {
      if (rawUrl.startsWith("/")) {
        const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
        return `${proto}//${window.location.host}${rawUrl}`;
      }
      return rawUrl;
    };

    const attachWs = (wsUrl: string, ticket: string) => {
      if (disposed) return;
      const ws = new WebSocket(resolveWsUrl(wsUrl));
      ws.binaryType = "arraybuffer";
      wsRef.current = ws;
      setWsStatus("connecting");

      ws.onopen = () => {
        if (disposed) {
          try {
            ws.close();
          } catch {}
          return;
        }
        retryCount = 0;
        wsOpenedAtMs = performance.now();
        zeroFrameKfRequested = false;
        ws.send(JSON.stringify({ op: "auth", ticket }));
        setWsStatus("live");
        // 建连后立刻要一帧 IDR 确保 0ms 首屏出画
        ws.send(encodeVideoAckPacket(0, true, 0));
      };

      ws.onmessage = (ev) => {
        if (disposed || !(ev.data instanceof ArrayBuffer)) return;
        const buf = ev.data;
        if (buf.byteLength <= 1) return; // 1B 心跳包

        const u8 = new Uint8Array(buf);
        // 1. 远端音频包 (OP_AUDIO_FRAME = 0x13)
        if (isRemoteAudioPacket(buf)) {
          if (visibleRef.current) {
            audio.enqueuePacket(buf);
          }
          return;
        }

        // 2. 远端光标形态同步 (严格校验 7 字节 OP_CURSOR_SHAPE_SYNC = 0x08，杜绝宽度低字节为 8 的 RGBA 软帧误判)
        if (buf.byteLength === 7 && u8[0] === OP_CURSOR_SHAPE_SYNC) {
          const shape = u8[1];
          const isVisible = u8[2] !== 0;
          lastRemoteCursorRef.current = { shape, visible: isVisible };
          const nextCursor = resolveEffectiveCursorCss(shape, isVisible, cursorModeRef.current);
          setCursorCss((prev) => (prev === nextCursor ? prev : nextCursor));
          return;
        }

        if (buf.byteLength < 12) return;
        const dv = new DataView(buf);

        // 3. 硬件编码 H.264 / HEVC / Dual-YUV444 包
        if (buf.byteLength >= 20 && dv.getUint32(0, true) === LIVE_H264_PACKET_MAGIC) {
          const nowPkt = performance.now();
          rxWindowBytes += buf.byteLength;
          const winElapsed = nowPkt - rxWindowStartMs;
          if (winElapsed >= 250) {
            liveRxKbps = Math.round((rxWindowBytes * 8) / winElapsed);
            rxWindowBytes = 0;
            rxWindowStartMs = nowPkt;
          }
          if (prevPacketAtMs > 0) {
            const gap = nowPkt - prevPacketAtMs;
            if (gap < 250) {
              const expectedGap = 1000 / Math.max(15, fpsCapRef.current);
              const dev = Math.abs(gap - expectedGap);
              jitterEwmaMs = jitterEwmaMs * 0.85 + dev * 0.15;
            }
          }
          prevPacketAtMs = nowPkt;
          if (visibleRef.current && decoderRef.current) {
            decoderRef.current.decodePacket(buf);
          }
          return;
        }

        // 3.5 KuKu-GFX 混合瓦片补丁包 ("KUTL")：忽略避免误走裸 RGBA 校验分支
        if (buf.byteLength >= 8 && dv.getUint32(0, true) === LIVE_TILE_PATCH_MAGIC) {
          return;
        }

        // 4. 裸 RGBA 软帧兜底：[w(u32 LE)][h(u32 LE)][seq(u32 LE)][rgba...]
        if (visibleRef.current && ctx) {
          const w = dv.getUint32(0, true);
          const h = dv.getUint32(4, true);
          const seq = dv.getUint32(8, true);
          if (w > 0 && h > 0 && w <= 8192 && h <= 8192 && buf.byteLength === 12 + w * h * 4) {
            ensureCanvasSize(w, h);
            const pixels = new Uint8ClampedArray(buf, 12, w * h * 4);
            ctx.putImageData(new ImageData(pixels, w, h), 0, 0);
            framesCounterRef.current += 1;
            renderedFramesTotal += 1;
            sendFrameAck(seq, 1);
          }
        }
      };

      ws.onclose = () => {
        if (disposed) return;
        if (wsRef.current === ws) {
          wsRef.current = null;
        }
        // 若底层 KRP 会话仍在线且仅是本地 frame_ws 瞬断或 StrictMode 复用，自动续签新一次性票据重连
        if (sessionStateRef.current === "Connected" && retryCount < 4) {
          retryCount += 1;
          setWsStatus("connecting");
          const delay = Math.min(2000, 250 * retryCount);
          reconnectTimer = window.setTimeout(() => {
            if (disposed || sessionStateRef.current !== "Connected") return;
            void invoke<KrpFrameWsEndpoint>("krp_issue_ticket", { sessionId })
              .then((fresh) => {
                if (disposed) return;
                decoderRef.current?.resetForResubscribe();
                attachWs(fresh.wsUrl, fresh.ticket);
              })
              .catch(() => {
                if (!disposed) setWsStatus("closed");
              });
          }, delay);
        } else {
          setWsStatus("closed");
        }
      };
    };

    void (async () => {
      const support = await probeWebCodecsH264().catch(() => null);
      if (disposed) return;

      if (support) {
        const decoder = new HardwareH264StreamDecoder(
          support.codec,
          (
            frame: VideoFrame,
            width: number,
            height: number,
            seq: number,
            decodeMs: number,
            _isHevc: boolean,
            remainingBacklog: number
          ) => {
            if (disposed || !visibleRef.current || !ctx || !canvas) {
              frame.close();
              return;
            }
            if (pendingVideoFrame) {
              try {
                pendingVideoFrame.frame.close();
              } catch {}
            }
            pendingYuv444 = null;
            pendingVideoFrame = { frame, width, height };
            scheduleDrawLatest();
            pendingAckSeq = seq;
            pendingAckDecodeMs = decodeMs;
            if (remainingBacklog === 0 && !ackFlushScheduled) {
              flushCoalescedAck();
            } else if (!ackFlushScheduled) {
              ackFlushScheduled = true;
              queueMicrotask(flushCoalescedAck);
            }
          },
          () => {
            if (!disposed) requestKeyframeNow();
          },
          () => {
            triggerRgbaFallback("WebCodecs 硬件解码异常，已自动切换 RGBA 软帧渲染");
          },
          support.hardwareAcceleration,
          support.hevcCodec ?? null,
          () => {
            if (!disposed) requestKeyframeNow();
          }
        );

        // 接通 Dual-YUV444 BT.709 原彩渲染回调（rAF 合并绘制，避免单 VSync 多次 CPU 重建）
        decoder.onYuv444Frame = (
          planes: DualYuv444Planes,
          width: number,
          height: number,
          seq: number,
          decodeMs: number,
          remainingBacklog: number
        ) => {
          if (disposed || !visibleRef.current || !ctx || !canvas) return;
          if (width < 2 || height < 2 || (width & 1) !== 0 || (height & 1) !== 0) {
            return;
          }
          if (pendingVideoFrame) {
            try {
              pendingVideoFrame.frame.close();
            } catch {}
            pendingVideoFrame = null;
          }
          pendingYuv444 = { planes, width, height };
          scheduleDrawLatest();
          pendingAckSeq = seq;
          pendingAckDecodeMs = decodeMs;
          if (remainingBacklog === 0 && !ackFlushScheduled) {
            flushCoalescedAck();
          } else if (!ackFlushScheduled) {
            ackFlushScheduled = true;
            queueMicrotask(flushCoalescedAck);
          }
        };
        decoder.onYuv444StateChange = (active: boolean) => {
          if (!disposed) setLiveYuv444(active);
        };
        decoderRef.current = decoder;
      } else {
        triggerRgbaFallback("当前环境不支持 WebCodecs 硬解，已自动切换 RGBA 兼容模式");
      }

      // 防止 React StrictMode 二次挂载复用到已消费的一次性 ticket
      let wsUrl = endpoint.wsUrl;
      let ticket = endpoint.ticket;
      if (consumedInitialTicketRef.current === endpoint.ticket) {
        try {
          const fresh = await invoke<KrpFrameWsEndpoint>("krp_issue_ticket", { sessionId });
          if (disposed) return;
          wsUrl = fresh.wsUrl;
          ticket = fresh.ticket;
        } catch {
          if (!disposed) setWsStatus("closed");
          return;
        }
      } else {
        consumedInitialTicketRef.current = endpoint.ticket;
      }
      attachWs(wsUrl, ticket);
    })();

    const fpsTimer = window.setInterval(() => {
      setFpsNow(framesCounterRef.current);
      framesCounterRef.current = 0;
      // 零帧自愈看门狗：连上 frame_ws 后若长时间 0 帧出画，先补要 IDR，仍无出画自动切 RGBA 软帧，杜绝永久黑屏！
      if (
        !disposed &&
        visibleRef.current &&
        sessionStateRef.current === "Connected" &&
        renderedFramesTotal === 0 &&
        wsOpenedAtMs > 0 &&
        wsRef.current?.readyState === WebSocket.OPEN
      ) {
        const waited = performance.now() - wsOpenedAtMs;
        if (waited >= 2200 && !zeroFrameKfRequested) {
          zeroFrameKfRequested = true;
          requestKeyframeNow();
        } else if (waited >= 5200 && !rgbaFallbackTriggered) {
          triggerRgbaFallback("硬件视频流首帧超时，已自动切换 RGBA 兼容渲染");
        }
      }
    }, 1000);

    return () => {
      disposed = true;
      window.clearInterval(fpsTimer);
      if (drawRafId !== null) {
        cancelAnimationFrame(drawRafId);
        drawRafId = null;
      }
      if (pendingVideoFrame) {
        try {
          pendingVideoFrame.frame.close();
        } catch {}
        pendingVideoFrame = null;
      }
      pendingYuv444 = null;
      if (reconnectTimer !== null) {
        window.clearTimeout(reconnectTimer);
      }
      try {
        const ws = wsRef.current;
        if (ws) {
          if (ws.readyState === WebSocket.OPEN) {
            ws.send(new Uint8Array([OP_INPUT_RELEASE_ALL]));
          }
          ws.close();
        }
      } catch {}
      decoderRef.current?.dispose();
      audio.dispose();
      wsRef.current = null;
      decoderRef.current = null;
      audioRef.current = null;
    };
  }, [endpoint.wsUrl, endpoint.ticket, sessionId, requestKeyframeNow, sendFrameAck]);

  useEffect(() => {
    audioRef.current?.setEnabled(!muted && visible);
  }, [muted, visible]);

  // 精准映射鼠标至远端 0..65535（canvas 尺寸已由 StageViewportEngine 严格贴合内容区，无黑边误差）
  const toNormCoords65535 = (e: React.PointerEvent<HTMLCanvasElement> | React.MouseEvent<HTMLCanvasElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const nx = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
    const ny = Math.max(0, Math.min(1, (e.clientY - rect.top) / Math.max(1, rect.height)));
    return { x: Math.round(nx * 65535), y: Math.round(ny * 65535) };
  };

  const mouseButtonMask = (btn: number) => {
    if (btn === 0) return 0x01;
    if (btn === 2) return 0x02;
    if (btn === 1) return 0x04;
    if (btn === 3) return 0x08; // 浏览器后退侧键
    if (btn === 4) return 0x10; // 浏览器前进侧键
    return 0;
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const drag = panDragRef.current;
    if (drag) {
      const nextX = drag.origX + (e.clientX - drag.startX);
      const nextY = drag.origY + (e.clientY - drag.startY);
      setViewportState((prev) => ({
        ...prev,
        panOffset: { x: nextX, y: nextY },
      }));
      return;
    }
    buttonsRef.current = e.buttons & 0x1f;
    const { x, y } = toNormCoords65535(e);
    const now = performance.now();
    // 首帧即时发送（0ms 延迟），高频 125–1000Hz 连续移动在单帧内 rAF 合并避免拥塞
    if (moveRafRef.current === null && now - lastHoverSendAtRef.current >= 12) {
      lastHoverSendAtRef.current = now;
      sendPointer(false, buttonsRef.current, x, y);
      return;
    }
    pendingMoveRef.current = { x, y };
    if (moveRafRef.current === null) {
      moveRafRef.current = requestAnimationFrame(() => {
        moveRafRef.current = null;
        const pt = pendingMoveRef.current;
        pendingMoveRef.current = null;
        if (!pt) return;
        lastHoverSendAtRef.current = performance.now();
        sendPointer(false, buttonsRef.current, pt.x, pt.y);
      });
    }
  };

  const moveImeAnchorToClientPoint = useCallback((clientX: number, clientY: number) => {
    const ime = imeInputRef.current;
    if (!ime) return;
    const maxX = Math.max(8, window.innerWidth - 16);
    const maxY = Math.max(8, window.innerHeight - 24);
    ime.style.left = `${Math.round(Math.max(8, Math.min(maxX, clientX)))}px`;
    ime.style.top = `${Math.round(Math.max(8, Math.min(maxY, clientY)))}px`;
  }, []);

  const handlePointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    cancelPendingHoverMove();
    moveImeAnchorToClientPoint(e.clientX, e.clientY);
    focusStageInput();
    setControlOpen(false);
    // 画面溢出时支持中键拖拽或 Alt + 左键拖拽平移视口（不会把拖拽手势泄露给远端）
    if (metrics.isOverflowing && (e.button === 1 || (e.altKey && e.button === 0))) {
      if (e.altKey) {
        altPanUsedRef.current = true;
        releaseAllRemoteInputs();
      }
      panDragRef.current = {
        startX: e.clientX,
        startY: e.clientY,
        origX: metrics.panOffset.x,
        origY: metrics.panOffset.y,
      };
      try {
        e.currentTarget.setPointerCapture(e.pointerId);
        activePointerIdRef.current = e.pointerId;
      } catch {}
      return;
    }
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
      activePointerIdRef.current = e.pointerId;
    } catch {}
    buttonsRef.current = ((e.buttons & 0x1f) | mouseButtonMask(e.button)) & 0x1f;
    const { x, y } = toNormCoords65535(e);
    lastHoverSendAtRef.current = performance.now();
    sendPointer(false, buttonsRef.current, x, y);
  };

  const handlePointerUp = (e: React.PointerEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    cancelPendingHoverMove();
    if (activePointerIdRef.current === e.pointerId) {
      activePointerIdRef.current = null;
      try {
        if (e.currentTarget.hasPointerCapture(e.pointerId)) {
          e.currentTarget.releasePointerCapture(e.pointerId);
        }
      } catch {}
    }
    if (panDragRef.current) {
      panDragRef.current = null;
      return;
    }
    buttonsRef.current = (buttonsRef.current & ~mouseButtonMask(e.button)) & 0x1f;
    const { x, y } = toNormCoords65535(e);
    lastHoverSendAtRef.current = performance.now();
    sendPointer(false, buttonsRef.current, x, y);
  };

  const handlePointerCancel = (e: React.PointerEvent<HTMLCanvasElement>) => {
    cancelPendingHoverMove();
    activePointerIdRef.current = null;
    if (panDragRef.current) {
      panDragRef.current = null;
    }
    if (buttonsRef.current !== 0) {
      buttonsRef.current = 0;
      const { x, y } = toNormCoords65535(e);
      sendPointer(false, 0, x, y);
    }
  };

  const applyCursorMode = async (nextMode: CursorDisplayMode) => {
    const prevMode = cursorMode;
    setCursorMode(nextMode);
    cursorModeRef.current = nextMode;
    const cur = lastRemoteCursorRef.current;
    setCursorCss(resolveEffectiveCursorCss(cur.shape, cur.visible, nextMode));
    try {
      await invoke("krp_set_cursor_capture", {
        sessionId,
        captureCursor: nextMode === "remote",
      });
      onNotify?.(
        nextMode === "controller"
          ? "已切换为本地零延迟光标（始终可见）"
          : "已切换为远端画面内嵌光标"
      );
    } catch (e) {
      setCursorMode(prevMode);
      cursorModeRef.current = prevMode;
      setCursorCss(resolveEffectiveCursorCss(cur.shape, cur.visible, prevMode));
      onNotify?.(`光标模式切换失败：${String(e)}`);
    }
  };

  const toggleImeBridge = () => {
    setImeBridgeEnabled((prev) => {
      const next = !prev;
      imeBridgeRef.current = next;
      requestAnimationFrame(() => {
        if (next) {
          imeInputRef.current?.focus({ preventScroll: true });
        } else {
          composingRef.current = false;
          canvasRef.current?.focus({ preventScroll: true });
        }
      });
      onNotify?.(
        next
          ? "已开启本地中文输入法桥接（适合被控端无中文输入法时使用）"
          : "已切回原生 HID 键盘直通（推荐，直接使用远端系统输入法与快捷键）"
      );
      return next;
    });
  };

  const applyQuality = async (nextPreset: string, nextFps: number, nextYuv444: boolean) => {
    const prevQuality = quality;
    const prevFps = fpsCap;
    const prevYuv = yuv444;
    setQuality(nextPreset);
    setFpsCap(nextFps);
    setYuv444(nextYuv444);
    try {
      await invoke("krp_set_quality", {
        sessionId,
        preset: nextPreset,
        maxFps: nextFps,
        yuv444: nextYuv444,
      });
    } catch (e) {
      setQuality(prevQuality);
      setFpsCap(prevFps);
      setYuv444(prevYuv);
      onNotify?.(`画质切换失败：${String(e)}`);
    }
  };

  const handleTargetSwitch = async (targetId: string) => {
    const prevTarget = activeTargetId;
    setActiveTargetId(targetId);
    lastFitAppliedRef.current = { targetId: "", w: 0, h: 0, at: 0 };
    fitErrorNotifiedRef.current = null;
    try {
      await invoke("krp_switch_target", { sessionId, targetId, maxFps: fpsCap });
      decoderRef.current?.resetForResubscribe();
      requestKeyframeNow();
      if (controlOpen && controlTab === "display") {
        void loadDisplayModes(targetId);
      }
    } catch (e) {
      setActiveTargetId(prevTarget);
      onNotify?.(`切换显示器失败：${String(e)}`);
    }
  };

  const refreshTargetsNow = async () => {
    try {
      const fresh = await invoke<KrpTargetView[]>("krp_refresh_targets", { sessionId });
      if (fresh.length > 0) setTargets(fresh);
      await loadDisplayModes(activeTargetId);
    } catch (e) {
      onNotify?.(`刷新显示器列表失败：${String(e)}`);
    }
  };

  const applyRemoteResolution = async (
    width: number,
    height: number,
    opts?: { hiDpi?: boolean | null; scalePercent?: number | null; permanent?: boolean }
  ) => {
    setApplyingRes(true);
    try {
      const permanent = opts?.permanent ?? resPermanent;
      const detail = await invoke<string>("krp_set_display_resolution", {
        sessionId,
        targetId: activeTargetId,
        width,
        height,
        hiDpi: opts?.hiDpi ?? null,
        permanent,
        scalePercent: opts?.scalePercent ?? null,
      });
      decoderRef.current?.resetForResubscribe();
      requestKeyframeNow();
      const fresh = await invoke<KrpTargetView[]>("krp_refresh_targets", { sessionId }).catch(() => null);
      if (fresh && fresh.length > 0) setTargets(fresh);
      await loadDisplayModes(activeTargetId);
      onNotify?.(
        width === 0 && height === 0
          ? `已还原被控端原始分辨率 (${detail})`
          : `已切换远端分辨率：${detail}${opts?.scalePercent ? ` · 缩放 ${opts.scalePercent}%` : ""}`
      );
    } catch (e) {
      onNotify?.(`调整远端分辨率失败：${String(e)}`);
    } finally {
      setApplyingRes(false);
    }
  };

  const toggleFitWindowRes = () => {
    setFitWindowRes((prev) => {
      const next = !prev;
      try {
        window.localStorage.setItem("deskhub.krp.fitWindowRes", next ? "1" : "0");
      } catch {}
      lastFitAppliedRef.current = { targetId: "", w: 0, h: 0, at: 0 };
      fitErrorNotifiedRef.current = null;
      if (next) {
        setViewportState((vp) => ({ ...vp, scaleMode: "adaptive", panOffset: { x: 0, y: 0 } }));
        onNotify?.("已开启窗口/全屏自适应分辨率（物理屏自动匹配最接近模式，虚拟屏支持任意比例）");
      } else {
        void applyRemoteResolution(0, 0, { permanent: false });
      }
      return next;
    });
  };

  const handleCreateVirtualDisplay = async () => {
    setVddBusy(true);
    try {
      let w = 1920;
      let h = 1080;
      if (vddPreset === "window") {
        const dims = computeTargetFitDims(stageSize.w, stageSize.h, dpr, fullscreen);
        w = dims.reqW;
        h = dims.reqH;
      } else if (vddPreset === "1440p") {
        w = 2560;
        h = 1440;
      } else if (vddPreset === "1600p") {
        w = 2560;
        h = 1600;
      } else if (vddPreset === "4k") {
        w = 3840;
        h = 2160;
      }
      const prevIds = new Set(targets.map((t) => t.id));
      const nextTargets = await invoke<KrpTargetView[]>("krp_create_virtual_display", {
        sessionId,
        width: w,
        height: h,
        refreshRate: vddFps,
        hiDpi: vddScale > 100,
        name: "DeskHub 虚拟显示器",
        scalePercent: vddScale,
      });
      setTargets(nextTargets);
      const created =
        nextTargets.find((t) => t.isVirtual && !prevIds.has(t.id)) ??
        nextTargets.find((t) => t.isVirtual);
      if (created) {
        createdVirtualIdsRef.current.add(created.id);
        await handleTargetSwitch(created.id);
        onNotify?.(
          `已创建并切换至虚拟显示器「${created.name}」(${created.width}×${created.height} @ ${created.refreshRate}Hz)`
        );
      } else {
        onNotify?.("虚拟显示器已创建，请在顶栏切换查看");
      }
    } catch (e) {
      onNotify?.(`创建虚拟显示器失败：${String(e)}`);
    } finally {
      setVddBusy(false);
    }
  };

  const handleRemoveVirtualDisplay = async (targetId: string) => {
    setVddBusy(true);
    try {
      const nextTargets = await invoke<KrpTargetView[]>("krp_remove_virtual_display", {
        sessionId,
        targetId,
      });
      createdVirtualIdsRef.current.delete(targetId);
      setTargets(nextTargets);
      if (activeTargetId === targetId && nextTargets.length > 0) {
        setActiveTargetId(nextTargets[0].id);
        decoderRef.current?.resetForResubscribe();
        requestKeyframeNow();
      }
      onNotify?.("已移除远端虚拟显示器");
    } catch (e) {
      onNotify?.(`移除虚拟显示器失败：${String(e)}`);
    } finally {
      setVddBusy(false);
    }
  };

  const handleScaleMode = (mode: StageScaleMode) => {
    setViewportState((prev) => ({
      ...prev,
      scaleMode: mode,
      panOffset: { x: 0, y: 0 },
    }));
  };

  const handleScreenshot = async () => {
    const canvas = canvasRef.current;
    if (!canvas || canvas.width === 0) return;
    const dataUrl = canvas.toDataURL("image/png");
    const base64 = dataUrl.replace(/^data:image\/png;base64,/, "");
    try {
      const saved = await invoke<string>("save_canvas_png", { title, pngBase64: base64 });
      onNotify?.(`截图已保存：${saved}`);
    } catch (e) {
      onNotify?.(`截图失败：${String(e)}`);
    }
  };

  const handleSendCombo = async (combo: string, label: string) => {
    try {
      await invoke("krp_send_key_combo", { sessionId, combo });
      onNotify?.(`已发送 ${label}`);
    } catch (e) {
      onNotify?.(`发送 ${label} 失败：${String(e)}`);
    }
  };

  const isDisconnected =
    sessionState === "Disconnected" || sessionState === "Failed" || wsStatus === "closed";

  const inputWarning = useMemo<{ key: string; title: string; detail: string } | null>(() => {
    const status = inputDiag?.lastInputAckStatus;
    if (status === "rejected_permission") {
      return {
        key: "rejected_permission",
        title: "被控端已拒绝键鼠操控权限",
        detail:
          "当前设备仅获授只读查看权限（缺少 desktop_control），请在被控端 KuKu Remote 安全中心开启操控权限或重新授权本机。",
      };
    }
    if (status === "rejected_paused") {
      return {
        key: "rejected_paused",
        title: "被控端已暂停远程键鼠输入",
        detail: "被控端处于防误触暂停/隐私保护状态，请在被控端恢复允许远控输入。",
      };
    }
    if (status === "unsupported") {
      return {
        key: "unsupported",
        title: "当前远端目标不支持键鼠注入",
        detail: "该被控目标仅支持画面查看。",
      };
    }
    const activeTargetHint =
      targets.find((t) => t.id === activeTargetId)?.missingPermissionsHint ??
      endpoint.missingPermissionsHint;
    if (activeTargetHint) {
      return {
        key: `hint:${activeTargetHint}`,
        title: "被控端缺少系统输入/录屏权限",
        detail: activeTargetHint,
      };
    }
    return null;
  }, [inputDiag?.lastInputAckStatus, targets, endpoint.missingPermissionsHint, activeTargetId]);

  const virtualTargets = useMemo(() => targets.filter((t) => t.isVirtual), [targets]);
  const hostSupportsVirtualDisplay = useMemo(
    () =>
      targets.some((t) => t.supportsVirtualDisplay) ||
      ["windows", "macos", "linux"].includes((endpoint.hostPlatform || "").toLowerCase()),
    [targets, endpoint.hostPlatform]
  );
  const virtualDisplayReady = useMemo(
    () => targets.some((t) => t.virtualDisplayReady === true),
    [targets]
  );
  const windowFitPreview = useMemo(() => {
    const dims = computeTargetFitDims(stageSize.w, stageSize.h, dpr, fullscreen);
    return { w: dims.reqW, h: dims.reqH };
  }, [stageSize.w, stageSize.h, dpr, fullscreen, computeTargetFitDims]);

  const inputStatusBadge = useMemo(() => {
    const status = inputDiag?.lastInputAckStatus ?? "none";
    if (status === "rejected_permission") {
      return { label: "权限被拒 (只读)", cls: "bg-rose-500/15 text-rose-400 border-rose-500/30" };
    }
    if (status === "rejected_paused") {
      return { label: "远端已暂停输入", cls: "bg-amber-500/15 text-amber-400 border-amber-500/30" };
    }
    if (status === "unsupported") {
      return { label: "目标不支持输入", cls: "bg-amber-500/15 text-amber-400 border-amber-500/30" };
    }
    if (status === "acked") {
      return { label: "键鼠已确认 (ACK)", cls: "bg-emerald-500/15 text-emerald-400 border-emerald-500/30" };
    }
    return {
      label: wsStatus === "live" ? "就绪 · 等待首次输入" : "IPC 兜底就绪",
      cls: "bg-sky-500/15 text-sky-400 border-sky-500/30",
    };
  }, [inputDiag?.lastInputAckStatus, wsStatus]);

  const statusDotClass = isDisconnected
    ? "bg-rose-500"
    : wsStatus === "live"
    ? "bg-emerald-400"
    : "bg-amber-400 animate-pulse";

  return (
    <div className="relative w-full h-full flex flex-col bg-black overflow-hidden select-none">
      {/* 顶部标题栏控制按钮 + 二级弹出「控制中心」（通过 Portal 挂载到顶栏 Ctrl+K 左侧；全屏模式下完全隐藏，零画布遮挡） */}
      {controlSlotEl &&
        !fullscreen &&
        createPortal(
          <div
            ref={controlWrapRef}
            data-titlebar-control
            onMouseDown={(e) => e.stopPropagation()}
            onClick={(e) => e.stopPropagation()}
            className="relative flex items-center"
          >
            <button
              onClick={() => setControlOpen((o) => !o)}
              className={`h-7 px-2.5 rounded-lg text-[11px] font-medium inline-flex items-center gap-1.5 transition ${
                controlOpen ? "ku-primary-btn shadow-xs" : "ku-chip hover:border-blue-500/50"
              }`}
              title="打开 KuKu Remote 状态与控制中心"
            >
              <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${statusDotClass}`} />
              <SlidersHorizontal size={11} className="opacity-85" />
              <span className={showHudBadge ? "font-mono" : ""}>
                {showHudBadge ? `${fpsNow} fps` : "控制"}
              </span>
              {fitWindowRes && (
                <span
                  className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                    controlOpen ? "bg-white/90" : "bg-sky-400"
                  }`}
                  title="已开启窗口/全屏自适应分辨率"
                />
              )}
              <ChevronDown
                size={11}
                className={`opacity-80 transition-transform ${controlOpen ? "rotate-180" : ""}`}
              />
            </button>

            {/* KuKu Remote 二级弹出「控制中心」浮层面板（状态遥测 + 快捷动作 + 4 选项卡全收纳于此） */}
            {controlOpen && (
              <div
                onMouseDown={(e) => e.stopPropagation()}
                className="absolute top-[34px] right-0 w-[400px] max-w-[94vw] max-h-[82vh] overflow-y-auto rounded-2xl ku-popover shadow-2xl p-3.5 z-50 space-y-3 text-xs"
              >
            {/* 顶部状态摘要 + 多显示器切换 */}
            <div className="p-2.5 rounded-xl ku-segment-bg space-y-2">
              <div className="flex items-center justify-between gap-2 text-[11px]">
                <span className="inline-flex items-center gap-1.5 min-w-0">
                  <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${statusDotClass}`} />
                  <span className="font-semibold truncate">{endpoint.transportLabel}</span>
                  <span className="opacity-50">·</span>
                  <span className="inline-flex items-center gap-0.5 ku-muted shrink-0">
                    <ShieldCheck size={11} className="text-emerald-400" />
                    {endpoint.encryptionLabel}
                  </span>
                </span>
                <span className="inline-flex items-center gap-1 font-mono text-[10.5px] ku-muted shrink-0">
                  <span className="text-emerald-500 font-semibold">LIVE</span>
                  <span>{resolution.w > 0 ? `${resolution.w}×${resolution.h}` : "等待首帧"}</span>
                  <span>·</span>
                  <span>{fpsNow} fps</span>
                  {liveYuv444 && (
                    <span className="px-1 py-px rounded bg-sky-500/20 text-sky-400 text-[9.5px] font-semibold">
                      4:4:4
                    </span>
                  )}
                </span>
              </div>

              {targets.length > 0 && (
                <div className="flex items-center gap-1.5 pt-1.5 border-t ku-divider text-[11px]">
                  <Monitor size={12} className="opacity-70 shrink-0" />
                  {targets.length > 1 ? (
                    <select
                      value={activeTargetId}
                      onChange={(e) => void handleTargetSwitch(e.target.value)}
                      className="flex-1 min-w-0 bg-transparent outline-none cursor-pointer truncate font-medium"
                    >
                      {targets.map((t, idx) => (
                        <option key={t.id} value={t.id} className="bg-zinc-900 text-zinc-100">
                          {t.isVirtual ? "[虚拟屏] " : `屏 ${idx + 1}: `}
                          {t.name} ({t.width}×{t.height})
                        </option>
                      ))}
                    </select>
                  ) : (
                    <span className="truncate font-medium">
                      {targets[0].isVirtual ? "[虚拟屏] " : ""}
                      {targets[0].name} ({targets[0].width}×{targets[0].height})
                    </span>
                  )}
                </div>
              )}
            </div>

            {/* 常用快捷操作条（无重复全屏按钮；全屏统一使用顶栏按钮或 F11） */}
            <div className="flex flex-wrap items-center gap-1.5">
              <button
                onClick={toggleFitWindowRes}
                className={`px-2.5 py-1.5 rounded-lg text-[11px] inline-flex items-center gap-1 transition ${
                  fitWindowRes ? "ku-primary-btn font-medium" : "ku-chip hover:opacity-90"
                }`}
                title="开启后将自动调整远端系统分辨率以贴合当前窗口或全屏（关闭/断开自动还原）"
              >
                <Maximize size={11} />
                <span>{fitWindowRes ? "已适配窗口" : "适配窗口"}</span>
              </button>

              <button
                onClick={() => setMuted((m) => !m)}
                className={`px-2.5 py-1.5 rounded-lg text-[11px] inline-flex items-center gap-1 ku-chip hover:opacity-90 ${
                  muted ? "text-rose-400" : ""
                }`}
                title={muted ? "取消静音" : "静音远端音频"}
              >
                {muted ? <VolumeX size={12} /> : <Volume2 size={12} />}
                <span>{muted ? "已静音" : "声音"}</span>
              </button>

              <button
                onClick={() =>
                  void invoke<boolean>("krp_push_local_clipboard", { sessionId })
                    .then((sent) =>
                      onNotify?.(sent ? "已同步本地剪贴板到远端" : "本地剪贴板与远端一致，无需重复发送")
                    )
                    .catch((e) => onNotify?.(String(e)))
                }
                className="px-2.5 py-1.5 rounded-lg text-[11px] inline-flex items-center gap-1 ku-chip hover:opacity-90"
                title="立即推送本地剪贴板（文本/图片）到远端"
              >
                <ClipboardCopy size={12} />
                <span>剪贴板</span>
              </button>

              <button
                onClick={() => {
                  setControlOpen(false);
                  void handleScreenshot();
                }}
                className="px-2.5 py-1.5 rounded-lg text-[11px] inline-flex items-center gap-1 ku-chip hover:opacity-90"
                title="截取远端画面保存 PNG"
              >
                <Camera size={12} />
                <span>截图</span>
              </button>

              {onDetach && (
                <button
                  onClick={() => {
                    setControlOpen(false);
                    onDetach();
                  }}
                  className="px-2.5 py-1.5 rounded-lg text-[11px] inline-flex items-center gap-1 ku-chip hover:opacity-90"
                  title="拆出独立窗口（不断线热迁移）"
                >
                  <ExternalLink size={12} />
                  <span>拆出</span>
                </button>
              )}
            </div>

            {/* 4 选项卡 */}
            <div className="grid grid-cols-4 gap-1 p-1 rounded-xl ku-segment-bg">
                  {(
                    [
                      { id: "video", label: "画面" },
                      { id: "display", label: "显示/虚拟屏" },
                      { id: "input", label: "操控" },
                      { id: "shortcuts", label: "快捷与会话" },
                    ] as const
                  ).map((t) => (
                    <button
                      key={t.id}
                      onClick={() => setControlTab(t.id)}
                      className={`py-1.5 rounded-lg text-[11px] font-medium transition truncate px-1 ${
                        controlTab === t.id ? "ku-segment-active" : "ku-muted hover:opacity-100"
                      }`}
                    >
                      {t.label}
                    </button>
                  ))}
                </div>

                {controlTab === "display" && (
                  <div className="space-y-3">
                    {/* 1. 窗口自适应分辨率 */}
                    <div className="flex items-center justify-between gap-2 p-2.5 rounded-xl ku-segment-bg">
                      <div className="min-w-0">
                        <div className="font-semibold inline-flex items-center gap-1">
                          <Maximize size={12} className="text-sky-400" />
                          自适应窗口 / 全屏分辨率
                        </div>
                        <div className="text-[10.5px] ku-muted leading-snug">
                          自动修改远端分辨率匹配当前画布 ({windowFitPreview.w}×{windowFitPreview.h})，物理屏自动回退最接近比例，关闭或断开自动还原
                        </div>
                      </div>
                      <button
                        onClick={toggleFitWindowRes}
                        className={`px-2.5 py-1 rounded-md text-[11px] font-semibold shrink-0 transition ${
                          fitWindowRes ? "ku-primary-btn" : "ku-chip"
                        }`}
                      >
                        {fitWindowRes ? "ON" : "OFF"}
                      </button>
                    </div>

                    {/* 2. 远端 OS 分辨率与 DPI 缩放 */}
                    <div className="space-y-2 pt-1 border-t ku-divider">
                      <div className="flex items-center justify-between">
                        <span className="font-semibold">远端显示器分辨率与缩放</span>
                        <div className="flex items-center gap-1">
                          <button
                            onClick={() => void applyRemoteResolution(0, 0, { permanent: false })}
                            disabled={applyingRes}
                            className="px-2 py-0.5 rounded-md ku-chip text-[10.5px] inline-flex items-center gap-1 hover:opacity-90 disabled:opacity-50"
                            title="还原被控端原始物理分辨率"
                          >
                            <RotateCcw size={10} /> 还原原始
                          </button>
                          <button
                            onClick={() => void refreshTargetsNow()}
                            disabled={displayModesLoading}
                            className="p-1 rounded-md ku-chip hover:opacity-90 disabled:opacity-50"
                            title="刷新远端显示器与分辨率列表"
                          >
                            <RefreshCw
                              size={11}
                              className={displayModesLoading ? "animate-spin" : ""}
                            />
                          </button>
                        </div>
                      </div>

                      {displayModesError && (
                        <div className="text-[10.5px] text-amber-400 break-words">
                          读取分辨率失败：{displayModesError}
                        </div>
                      )}

                      {displayModes ? (
                        <div className="space-y-2">
                          <div className="flex items-center justify-between text-[10.5px] ku-muted font-mono">
                            <span>
                              当前：{displayModes.currentWidth}×{displayModes.currentHeight}
                            </span>
                            <span>
                              原生：{displayModes.originalWidth}×{displayModes.originalHeight}
                            </span>
                          </div>

                          {displayModes.modes.length > 0 && (
                            <select
                              disabled={applyingRes}
                              value={`${displayModes.currentWidth}x${displayModes.currentHeight}`}
                              onChange={(e) => {
                                const [wStr, hStr] = e.target.value.split("x");
                                const w = Number(wStr);
                                const h = Number(hStr);
                                if (w > 0 && h > 0) {
                                  if (fitWindowRes) {
                                    setFitWindowRes(false);
                                    try {
                                      window.localStorage.setItem("deskhub.krp.fitWindowRes", "0");
                                    } catch {}
                                  }
                                  void applyRemoteResolution(w, h);
                                }
                              }}
                              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-900/90 text-zinc-100 border border-zinc-700/80 text-[11.5px] font-mono outline-none"
                            >
                              {displayModes.modes.map((m) => (
                                <option
                                  key={`${m.width}x${m.height}`}
                                  value={`${m.width}x${m.height}`}
                                  className="bg-zinc-900 text-zinc-100"
                                >
                                  {m.width} × {m.height}
                                  {m.isNative ? " (原生)" : ""}
                                  {m.hasHiDpi ? " · HiDPI" : ""}
                                </option>
                              ))}
                            </select>
                          )}

                          {displayModes.scaleOptions.length > 0 && (
                            <div className="space-y-1">
                              <div className="text-[10.5px] ku-muted">远端系统 DPI 缩放</div>
                              <div className="flex flex-wrap gap-1">
                                {displayModes.scaleOptions.map((pct) => (
                                  <button
                                    key={pct}
                                    disabled={applyingRes}
                                    onClick={() =>
                                      void applyRemoteResolution(
                                        displayModes.currentWidth,
                                        displayModes.currentHeight,
                                        { scalePercent: pct, hiDpi: pct > 100 }
                                      )
                                    }
                                    className={`px-2 py-1 rounded-md text-[11px] font-mono transition ${
                                      displayModes.currentScalePercent === pct
                                        ? "ku-primary-btn font-semibold"
                                        : "ku-chip hover:opacity-90"
                                    }`}
                                  >
                                    {pct}%
                                    {displayModes.recommendedScalePercent === pct ? " 推荐" : ""}
                                  </button>
                                ))}
                              </div>
                            </div>
                          )}

                          {displayModes.scaleOptions.length === 0 && displayModes.supportsHiDpi && (
                            <div className="flex items-center justify-between">
                              <span className="text-[11px] ku-muted">Retina / HiDPI 模式</span>
                              <button
                                disabled={applyingRes}
                                onClick={() =>
                                  void applyRemoteResolution(
                                    displayModes.currentWidth,
                                    displayModes.currentHeight,
                                    { hiDpi: !displayModes.currentHiDpi }
                                  )
                                }
                                className={`px-2.5 py-0.5 rounded-md text-[11px] font-semibold ${
                                  displayModes.currentHiDpi ? "ku-primary-btn" : "ku-chip"
                                }`}
                              >
                                {displayModes.currentHiDpi ? "ON" : "OFF"}
                              </button>
                            </div>
                          )}

                          <label className="flex items-center justify-between text-[10.5px] ku-muted cursor-pointer pt-0.5">
                            <span>永久写入远端系统（不勾选则断开后自动恢复原分辨率）</span>
                            <input
                              type="checkbox"
                              checked={resPermanent}
                              onChange={(e) => setResPermanent(e.target.checked)}
                            />
                          </label>
                        </div>
                      ) : (
                        <div className="text-[11px] ku-muted py-1">
                          {displayModesLoading ? "正在读取被控端分辨率列表..." : "点击右上角刷新获取分辨率列表"}
                        </div>
                      )}
                    </div>

                    {/* 3. 远端虚拟显示器（解决无显示器黑屏/白屏 & 任意比例自适应） */}
                    <div className="space-y-2.5 pt-2 border-t ku-divider">
                      <div className="flex items-center justify-between">
                        <div className="font-semibold inline-flex items-center gap-1">
                          <MonitorUp size={12} className="text-sky-400" />
                          远端虚拟显示器
                        </div>
                        <span
                          className={`px-1.5 py-0.5 rounded text-[10px] font-medium ${
                            virtualTargets.length > 0
                              ? "bg-emerald-500/15 text-emerald-400"
                              : virtualDisplayReady
                              ? "bg-sky-500/15 text-sky-400"
                              : "ku-chip"
                          }`}
                        >
                          {virtualTargets.length > 0
                            ? `已挂 ${virtualTargets.length} 块虚拟屏`
                            : virtualDisplayReady
                            ? "驱动已就绪"
                            : hostSupportsVirtualDisplay
                            ? "支持按需安装驱动"
                            : "以被控端能力为准"}
                        </span>
                      </div>
                      <div className="text-[10.5px] ku-muted leading-relaxed">
                        无物理显示器时创建虚拟屏（Windows MttVDD / macOS CGVirtualDisplay / Linux X11），可恢复 GPU/DWM 渲染彻底消除软件黑屏或白屏。
                      </div>

                      <div className="grid grid-cols-5 gap-1">
                        {(
                          [
                            { id: "window", label: "窗口" },
                            { id: "1080p", label: "1080P" },
                            { id: "1440p", label: "2K" },
                            { id: "1600p", label: "2.5K" },
                            { id: "4k", label: "4K" },
                          ] as const
                        ).map((opt) => (
                          <button
                            key={opt.id}
                            onClick={() => setVddPreset(opt.id)}
                            className={`py-1 rounded-md text-[10.5px] font-medium transition ${
                              vddPreset === opt.id ? "ku-primary-btn" : "ku-chip hover:opacity-90"
                            }`}
                          >
                            {opt.label}
                          </button>
                        ))}
                      </div>

                      <div className="flex items-center justify-between gap-2 text-[11px]">
                        <div className="flex items-center gap-1">
                          <span className="ku-muted">刷新率</span>
                          {([60, 120] as const).map((hz) => (
                            <button
                              key={hz}
                              onClick={() => setVddFps(hz)}
                              className={`px-2 py-0.5 rounded-md font-mono text-[10.5px] ${
                                vddFps === hz ? "ku-primary-btn" : "ku-chip"
                              }`}
                            >
                              {hz}Hz
                            </button>
                          ))}
                        </div>
                        <div className="flex items-center gap-1">
                          <span className="ku-muted">缩放</span>
                          {[100, 125, 150, 200].map((s) => (
                            <button
                              key={s}
                              onClick={() => setVddScale(s)}
                              className={`px-1.5 py-0.5 rounded-md font-mono text-[10.5px] ${
                                vddScale === s ? "ku-primary-btn" : "ku-chip"
                              }`}
                            >
                              {s}%
                            </button>
                          ))}
                        </div>
                      </div>

                      <button
                        onClick={() => void handleCreateVirtualDisplay()}
                        disabled={vddBusy}
                        className="w-full py-2 rounded-xl ku-primary-btn font-semibold inline-flex items-center justify-center gap-1.5 disabled:opacity-50"
                      >
                        <MonitorUp size={13} />
                        {vddBusy
                          ? "正在创建虚拟显示器（首次安装驱动可能需数秒）..."
                          : vddPreset === "window"
                          ? `创建并切换虚拟屏 (${windowFitPreview.w}×${windowFitPreview.h})`
                          : "创建并切换到虚拟显示器"}
                      </button>

                      {virtualTargets.length > 0 && (
                        <div className="space-y-1.5 pt-1">
                          {virtualTargets.map((vt) => (
                            <div
                              key={vt.id}
                              className="flex items-center justify-between gap-2 px-2.5 py-1.5 rounded-lg ku-segment-bg text-[11px]"
                            >
                              <div className="min-w-0">
                                <div className="font-medium truncate">{vt.name}</div>
                                <div className="text-[10px] ku-muted font-mono">
                                  {vt.width}×{vt.height} · {vt.refreshRate}Hz
                                </div>
                              </div>
                              <div className="flex items-center gap-1 shrink-0">
                                {activeTargetId !== vt.id && (
                                  <button
                                    onClick={() => void handleTargetSwitch(vt.id)}
                                    className="px-2 py-0.5 rounded-md ku-chip text-[10.5px] hover:opacity-90"
                                  >
                                    切换
                                  </button>
                                )}
                                <button
                                  onClick={() => void handleRemoveVirtualDisplay(vt.id)}
                                  disabled={vddBusy}
                                  className="px-2 py-0.5 rounded-md bg-rose-500/15 text-rose-400 hover:bg-rose-500/25 text-[10.5px] inline-flex items-center gap-0.5 disabled:opacity-50"
                                >
                                  <Trash2 size={10} /> 移除
                                </button>
                              </div>
                            </div>
                          ))}
                        </div>
                      )}

                      <label className="flex items-center justify-between text-[10.5px] ku-muted cursor-pointer">
                        <span>关闭会话时自动移除本次新建的虚拟屏（无头主机常驻可取消）</span>
                        <input
                          type="checkbox"
                          checked={autoRemoveVirtualOnClose}
                          onChange={(e) => setAutoRemoveVirtualOnClose(e.target.checked)}
                        />
                      </label>
                    </div>
                  </div>
                )}

                {controlTab === "video" && (
                  <div className="space-y-3">
                    <div className="flex items-center justify-between">
                      <span className="font-semibold">画面与帧率</span>
                      <button
                        onClick={() => setShowHudBadge((v) => !v)}
                        className={`px-2 py-0.5 rounded-md text-[11px] font-medium transition ${
                          showHudBadge ? "ku-primary-btn" : "ku-chip"
                        }`}
                      >
                        胶囊显示帧率
                      </button>
                    </div>

                    <div className="grid grid-cols-3 gap-1.5">
                      {QUALITY_OPTIONS.map((q) => (
                        <button
                          key={q.id}
                          onClick={() => void applyQuality(q.id, fpsCap, yuv444)}
                          className={`py-1.5 rounded-lg text-[11.5px] font-medium transition ${
                            quality === q.id ? "ku-primary-btn" : "ku-chip hover:opacity-90"
                          }`}
                        >
                          {q.label}
                        </button>
                      ))}
                    </div>

                    <div className="grid grid-cols-5 gap-1.5">
                      {FPS_OPTIONS.map((fps) => (
                        <button
                          key={fps}
                          onClick={() => void applyQuality(quality, fps, yuv444)}
                          className={`py-1.5 rounded-lg text-[11px] font-mono font-medium transition ${
                            fpsCap === fps ? "ku-primary-btn" : "ku-chip hover:opacity-90"
                          }`}
                        >
                          {fps}
                        </button>
                      ))}
                    </div>

                    <div className="space-y-1.5 pt-1 border-t ku-divider">
                      <div className="flex items-center justify-between">
                        <span className="ku-muted">画面缩放模式</span>
                        <div className="flex items-center gap-1">
                          {(
                            [
                              { id: "adaptive", label: "自适应" },
                              { id: "stretch", label: "拉伸铺满" },
                              { id: "cover", label: "填充" },
                            ] as const
                          ).map((m) => (
                            <button
                              key={m.id}
                              onClick={() => handleScaleMode(m.id)}
                              className={`px-2 py-0.5 rounded-md text-[11px] transition ${
                                viewportState.scaleMode === m.id ? "ku-primary-btn" : "ku-chip"
                              }`}
                            >
                              {m.label}
                            </button>
                          ))}
                        </div>
                      </div>

                      <div className="flex items-center justify-between py-1">
                        <div>
                          <div className="font-medium inline-flex items-center gap-1">
                            <Sparkles size={12} className="text-sky-400" />
                            YUV 4:4:4 原彩模式
                          </div>
                          <div className="text-[10.5px] ku-muted">代码/文字锐利无色度抽样（带宽略增）</div>
                        </div>
                        <button
                          onClick={() => void applyQuality(quality, fpsCap, !yuv444)}
                          className={`px-2.5 py-1 rounded-md text-[11px] font-semibold transition ${
                            yuv444 ? "ku-primary-btn" : "ku-chip"
                          }`}
                        >
                          {yuv444 ? "ON" : "OFF"}
                        </button>
                      </div>
                    </div>
                  </div>
                )}

                {controlTab === "input" && (
                  <div className="space-y-2.5">
                    <div className="p-2 rounded-xl ku-segment-bg flex items-center justify-between gap-2 text-[11px]">
                      <span className="ku-muted">操控回执</span>
                      <span
                        className={`px-2 py-0.5 rounded-md border font-medium ${inputStatusBadge.cls}`}
                      >
                        {inputStatusBadge.label}
                      </span>
                    </div>

                    <div className="flex items-center justify-between py-1 border-t ku-divider">
                      <div>
                        <div className="font-medium inline-flex items-center gap-1">
                          <MousePointer2 size={12} className="text-sky-400" />
                          光标显示模式
                        </div>
                        <div className="text-[10.5px] ku-muted">
                          {cursorMode === "controller"
                            ? "本地零延迟光标（始终可见，推荐）"
                            : "由被控端合入画面指针（隐藏本地光标）"}
                        </div>
                      </div>
                      <div className="inline-flex items-center gap-1 shrink-0">
                        <button
                          onClick={() => void applyCursorMode("controller")}
                          className={`px-2 py-1 rounded-md text-[11px] font-medium transition ${
                            cursorMode === "controller" ? "ku-primary-btn" : "ku-chip"
                          }`}
                        >
                          本地跟随
                        </button>
                        <button
                          onClick={() => void applyCursorMode("remote")}
                          className={`px-2 py-1 rounded-md text-[11px] font-medium transition ${
                            cursorMode === "remote" ? "ku-primary-btn" : "ku-chip"
                          }`}
                        >
                          远端内嵌
                        </button>
                      </div>
                    </div>

                    <div className="flex items-center justify-between py-1 border-t ku-divider">
                      <div>
                        <div className="font-medium inline-flex items-center gap-1">
                          <Keyboard size={12} className="text-sky-400" />
                          本地中文输入法桥接
                        </div>
                        <div className="text-[10.5px] ku-muted">
                          {imeBridgeEnabled
                            ? "开启：本地候选上屏推送文本"
                            : "关闭（推荐）：原生 HID 键码直通，不吞键"}
                        </div>
                      </div>
                      <button
                        onClick={toggleImeBridge}
                        className={`px-2.5 py-1 rounded-md text-[11px] font-semibold ${
                          imeBridgeEnabled ? "ku-primary-btn" : "ku-chip"
                        }`}
                      >
                        {imeBridgeEnabled ? "ON" : "OFF"}
                      </button>
                    </div>

                    <div className="flex items-center justify-between py-1 border-t ku-divider">
                      <div>
                        <div className="font-medium">远程音频播放</div>
                        <div className="text-[10.5px] ku-muted">实时接收被控端系统声音（IMA-ADPCM）</div>
                      </div>
                      <button
                        onClick={() => setMuted((m) => !m)}
                        className={`px-2.5 py-1 rounded-md text-[11px] font-semibold ${
                          !muted ? "ku-primary-btn" : "ku-chip"
                        }`}
                      >
                        {!muted ? "ON" : "OFF"}
                      </button>
                    </div>

                    <div className="flex items-center justify-between py-1 border-t ku-divider">
                      <div>
                        <div className="font-medium">自动同步本地剪贴板</div>
                        <div className="text-[10.5px] ku-muted">聚焦画布或按 Ctrl+V 时静默推送（防回环）</div>
                      </div>
                      <button
                        onClick={() => setAutoClipboard((v) => !v)}
                        className={`px-2.5 py-1 rounded-md text-[11px] font-semibold ${
                          autoClipboard ? "ku-primary-btn" : "ku-chip"
                        }`}
                      >
                        {autoClipboard ? "ON" : "OFF"}
                      </button>
                    </div>

                    <div className="grid grid-cols-2 gap-2 pt-2 border-t ku-divider">
                      <button
                        onClick={() => {
                          releaseAllRemoteInputs();
                          onNotify?.("已释放远端全部修饰键与按键");
                        }}
                        className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 font-medium"
                      >
                        释放卡住按键
                      </button>
                      <button
                        onClick={() => {
                          requestKeyframeNow();
                          onNotify?.("已请求远端刷新关键帧");
                        }}
                        className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 font-medium"
                      >
                        刷新关键帧 (IDR)
                      </button>
                    </div>

                    <div className="pt-1 text-[10.5px] ku-muted leading-relaxed space-y-1">
                      <div>
                        若被控端为 Windows 且前台是管理员提权窗口，需在被控端以管理员身份运行被控程序以突破系统 UIPI 拦截。
                      </div>
                    </div>
                  </div>
                )}

                {controlTab === "shortcuts" && (
                  <div className="space-y-3">
                    <div className="grid grid-cols-3 gap-1.5">
                      <button
                        onClick={() => void handleSendCombo("ctrl_alt_del", "Ctrl+Alt+Del")}
                        className="py-2 px-2 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1 font-medium text-[11px]"
                      >
                        <KeyRound size={12} /> Ctrl+Alt+Del
                      </button>
                      <button
                        onClick={() => void handleSendCombo("task_manager", "任务管理器")}
                        className="py-2 px-2 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1 font-medium text-[11px]"
                      >
                        <Terminal size={12} /> 任务管理器
                      </button>
                      <button
                        onClick={() => void handleSendCombo("lock_screen", "远端锁屏")}
                        className="py-2 px-2 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1 font-medium text-[11px]"
                      >
                        <Lock size={12} /> 远端锁屏
                      </button>
                    </div>

                    <div className="p-2.5 rounded-xl ku-segment-bg space-y-1 text-[11px] font-mono">
                      <div className="flex justify-between">
                        <span className="ku-muted">远端设备</span>
                        <span className="truncate max-w-[190px]">{endpoint.hostName || title}</span>
                      </div>
                      <div className="flex justify-between">
                        <span className="ku-muted">平台 / 链路</span>
                        <span>
                          {endpoint.hostPlatform || "-"} · {endpoint.transportLabel}
                        </span>
                      </div>
                      {endpoint.hostFingerprint && (
                        <div className="flex justify-between">
                          <span className="ku-muted">Ed25519 指纹</span>
                          <span className="text-emerald-500">{endpoint.hostFingerprint}</span>
                        </div>
                      )}
                    </div>
                  </div>
                )}

                {/* 底部全局重连 / 断开操作（KuKu 风格红字主动作） */}
                <div className="pt-2 border-t ku-divider flex items-center gap-2">
                  {onReconnect && (
                    <button
                      onClick={() => {
                        setControlOpen(false);
                        onReconnect();
                      }}
                      className="flex-1 py-2 rounded-xl ku-chip hover:opacity-90 font-medium inline-flex items-center justify-center gap-1.5"
                    >
                      <RefreshCw size={12} /> 重新连接
                    </button>
                  )}
                  {onDisconnect && (
                    <button
                      onClick={() => {
                        setControlOpen(false);
                        onDisconnect();
                      }}
                      className="flex-1 py-2 rounded-xl bg-rose-500/12 hover:bg-rose-500/20 text-rose-500 border border-rose-500/25 font-semibold inline-flex items-center justify-center gap-1.5 transition"
                    >
                      <Power size={12} /> 断开本次远控
                    </button>
                  )}
                </div>
              </div>
            )}
          </div>,
          controlSlotEl
        )}

      {/* 主视频画布容器（100% 满高画布，精确按 StageViewportEngine 计算出的像素位置与尺寸定位，零黑边偏移） */}
      <div
        ref={stageBoxRef}
        onClick={(e) => {
          if (controlOpen) setControlOpen(false);
          moveImeAnchorToClientPoint(e.clientX, e.clientY);
          focusStageInput();
        }}
        className="relative flex-1 min-h-0 w-full bg-black overflow-hidden"
      >
        {/* 被控端权限缺失 / 输入被拒（只读 / 暂停 / 辅助功能未授权）非阻塞诊断提示条 */}
        {!isDisconnected && inputWarning && dismissedWarningKey !== inputWarning.key && (
          <div
            onClick={(e) => e.stopPropagation()}
            className="absolute top-7 left-1/2 -translate-x-1/2 z-20 max-w-[92%] px-3 py-2 rounded-xl bg-amber-950/90 border border-amber-400/40 text-amber-100 shadow-2xl backdrop-blur flex items-start gap-2 text-[11.5px]"
          >
            <AlertTriangle size={14} className="text-amber-400 shrink-0 mt-0.5" />
            <div className="min-w-0">
              <div className="font-semibold text-amber-200">{inputWarning.title}</div>
              <div className="text-[11px] text-amber-100/90 break-words leading-snug">
                {inputWarning.detail}
              </div>
            </div>
            <button
              onClick={() => setDismissedWarningKey(inputWarning.key)}
              className="p-0.5 rounded hover:bg-amber-400/20 text-amber-300 shrink-0"
              title="关闭提示"
            >
              <X size={13} />
            </button>
          </div>
        )}

        {/* 可选中文/CJK IME 代理输入域（默认关闭，开启后自动跟随最后鼠标点击位置弹出中文候选框） */}
        {imeBridgeEnabled && (
          <textarea
            ref={imeInputRef}
            aria-label="Remote IME Input"
            autoComplete="off"
            autoCorrect="off"
            autoCapitalize="off"
            spellCheck={false}
            style={{ left: 24, top: 24 }}
            className="fixed opacity-0 pointer-events-none w-px h-px resize-none"
            onFocus={() => {
              if (autoClipboardRef.current) syncLocalClipboardSilent();
            }}
            onCompositionStart={() => {
              composingRef.current = true;
            }}
            onCompositionEnd={(e) => {
              composingRef.current = false;
              const committed = e.data || e.currentTarget.value;
              e.currentTarget.value = "";
              if (committed) {
                lastCommittedRef.current = { text: committed, at: performance.now() };
                sendTextCommit(committed);
              }
            }}
            onInput={(e) => {
              if (composingRef.current) return;
              const val = e.currentTarget.value;
              e.currentTarget.value = "";
              if (
                val &&
                lastCommittedRef.current.text === val &&
                performance.now() - lastCommittedRef.current.at < 80
              ) {
                return;
              }
              if (val && /[^\x20-\x7e]/.test(val)) {
                sendTextCommit(val);
              }
            }}
            onBlur={() => {
              composingRef.current = false;
            }}
            onPaste={(e) => {
              e.preventDefault();
              const t = e.clipboardData.getData("text");
              if (t) sendTextCommit(t);
            }}
          />
        )}

        <canvas
          ref={canvasRef}
          tabIndex={0}
          style={{
            position: "absolute",
            left: `${metrics.renderedLeft}px`,
            top: `${metrics.renderedTop}px`,
            width: `${metrics.renderedCssWidth}px`,
            height: `${metrics.renderedCssHeight}px`,
            imageRendering: metrics.isPixelated ? "pixelated" : "auto",
            cursor: cursorCss,
            touchAction: "none",
          }}
          className="outline-none"
          onContextMenu={(e) => e.preventDefault()}
          onAuxClick={(e) => e.preventDefault()}
          onPointerMove={handlePointerMove}
          onPointerDown={handlePointerDown}
          onPointerUp={handlePointerUp}
          onPointerCancel={handlePointerCancel}
          onLostPointerCapture={handlePointerCancel}
        />

        {/* 断线 / 失败态优雅恢复遮罩 */}
        {isDisconnected && (
          <div className="absolute inset-0 z-20 flex items-center justify-center bg-black/70 backdrop-blur-sm">
            <div className="w-[340px] rounded-2xl ku-popover p-5 shadow-2xl text-center space-y-3 text-xs">
              <div className="w-11 h-11 mx-auto rounded-2xl bg-rose-500/15 text-rose-500 flex items-center justify-center">
                <WifiOff size={20} />
              </div>
              <div className="space-y-1">
                <div className="text-sm font-semibold">远端 KRP 会话已断开</div>
                <div className="ku-muted break-words">
                  {statusMessage || "网络连接中断或远端已停止被控服务"}
                </div>
              </div>
              <div className="flex items-center justify-center gap-2 pt-1">
                {onReconnect && (
                  <button
                    onClick={onReconnect}
                    className="px-4 py-2 rounded-xl ku-primary-btn font-medium inline-flex items-center gap-1.5"
                  >
                    <RefreshCw size={13} /> 立即重连
                  </button>
                )}
                {onDisconnect && (
                  <button
                    onClick={onDisconnect}
                    className="px-3.5 py-2 rounded-xl ku-chip font-medium"
                  >
                    关闭标签
                  </button>
                )}
              </div>
            </div>
          </div>
        )}
      </div>
    </div>
  );
};
