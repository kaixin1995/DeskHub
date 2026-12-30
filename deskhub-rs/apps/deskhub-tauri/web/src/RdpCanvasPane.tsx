import React, { useCallback, useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { sendRdpKeyFast, sendRdpMouseFast, sendRdpUnicodeFast } from "./rdpStreamClient";
import {
  DOM_CODE_TO_SCANCODE,
  KBD_FLAGS_DOWN,
  KBD_FLAGS_EXTENDED,
  KBD_FLAGS_RELEASE,
  PTR_FLAGS_BUTTON1,
  PTR_FLAGS_BUTTON2,
  PTR_FLAGS_BUTTON3,
  PTR_FLAGS_DOWN,
  PTR_FLAGS_MOVE,
  PTR_FLAGS_WHEEL,
  type ScanCodeEntry,
} from "./scancodes";

export interface DecodedRdpDirtyRect {
  x: number;
  y: number;
  width: number;
  height: number;
  rgba: Uint8ClampedArray;
}

interface Props {
  sessionId: string;
  desktopWidth: number;
  desktopHeight: number;
  visible?: boolean;
  connected?: boolean;
  registerFrameHandler: (
    sessionId: string,
    handler: (rect: DecodedRdpDirtyRect) => void
  ) => () => void;
  onTelemetryChange?: (telemetry: { fps: number; kbps: number }) => void;
}

function clampRdpDesktopScale(dpr: number): number {
  const raw = Math.round((dpr * 100) / 25) * 25;
  return Math.max(100, Math.min(500, raw));
}

export const RdpCanvasPane: React.FC<Props> = ({
  sessionId,
  desktopWidth,
  desktopHeight,
  visible = true,
  connected = true,
  registerFrameHandler,
  onTelemetryChange,
}) => {
  const containerRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const ctxRef = useRef<CanvasRenderingContext2D | null>(null);
  const pendingRectsRef = useRef<DecodedRdpDirtyRect[]>([]);
  const rafIdRef = useRef<number>(0);
  const pendingMoveRef = useRef<{ x: number; y: number } | null>(null);
  const moveTimerRef = useRef<number>(0);
  const imeInputRef = useRef<HTMLInputElement>(null);
  const heldKeysRef = useRef<Map<string, ScanCodeEntry>>(new Map());
  const heldButtonsRef = useRef<Set<number>>(new Set());
  const lastClipSyncAtRef = useRef<number>(0);
  const lastCommittedRef = useRef<{ text: string; at: number }>({ text: "", at: 0 });
  const lastSentResizeRef = useRef<{ w: number; h: number; scale: number } | null>(null);
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const statsRef = useRef({ frames: 0, bytes: 0 });
  const onTelemetryRef = useRef(onTelemetryChange);
  onTelemetryRef.current = onTelemetryChange;

  useEffect(() => {
    lastSentResizeRef.current = null;
  }, [sessionId]);

  const syncLocalClipboardSilent = useCallback(() => {
    const now = performance.now();
    if (now - lastClipSyncAtRef.current < 300) return;
    lastClipSyncAtRef.current = now;
    // 仅在本机文本剪贴板确实发生变化时才推送，绝不覆盖远端刚刚复制的文件/图片/Excel 内容
    void invoke("rdp_sync_local_clipboard", { sessionId, onlyIfChanged: true }).catch(() => {});
  }, [sessionId]);

  const sendUnicodeText = useCallback(
    (text: string) => {
      if (!text) return;
      for (let i = 0; i < text.length; i++) {
        const cp = text.charCodeAt(i);
        sendRdpUnicodeFast(sessionId, KBD_FLAGS_DOWN, cp);
        sendRdpUnicodeFast(sessionId, KBD_FLAGS_RELEASE, cp);
      }
    },
    [sessionId]
  );

  // 将隐藏 IME 输入框定位到最近一次鼠标点击坐标，确保中文输入法候选框紧随点击位置弹出而非滞留屏幕中心
  const moveImeAnchorToClientPoint = useCallback((clientX: number, clientY: number) => {
    const el = imeInputRef.current;
    const box = containerRef.current;
    if (!el || !box) return;
    const rect = box.getBoundingClientRect();
    const localX = Math.max(16, Math.min(Math.max(16, rect.width - 140), clientX - rect.left));
    const localY = Math.max(16, Math.min(Math.max(16, rect.height - 48), clientY - rect.top));
    el.style.left = `${Math.round(localX)}px`;
    el.style.top = `${Math.round(localY)}px`;
  }, []);

  // 注册原始二进制脏矩形回调（60fps requestAnimationFrame 合批提交 + desynchronized 低延迟 Canvas2D）
  useEffect(() => {
    const canvas = canvasRef.current;
    ctxRef.current = canvas
      ? canvas.getContext("2d", { alpha: false, desynchronized: true }) ??
        canvas.getContext("2d", { alpha: false })
      : null;

    const flushRects = () => {
      rafIdRef.current = 0;
      const ctx =
        ctxRef.current ??
        canvasRef.current?.getContext("2d", { alpha: false, desynchronized: true }) ??
        canvasRef.current?.getContext("2d", { alpha: false }) ??
        null;
      ctxRef.current = ctx;
      const queue = pendingRectsRef.current;
      if (!ctx || queue.length === 0) {
        queue.length = 0;
        return;
      }
      pendingRectsRef.current = [];
      for (let i = 0; i < queue.length; i++) {
        const rect = queue[i];
        const expected = rect.width * rect.height * 4;
        if (rect.width === 0 || rect.height === 0 || rect.rgba.byteLength < expected) continue;
        // 直接基于二进制 ArrayBuffer 零拷贝构建 ImageData 视图
        const view = new Uint8ClampedArray(
          rect.rgba.buffer as ArrayBuffer,
          rect.rgba.byteOffset,
          expected
        );
        ctx.putImageData(new ImageData(view, rect.width, rect.height), rect.x, rect.y);
      }
    };

    const unregister = registerFrameHandler(sessionId, (rect) => {
      if (rect.width === 0 || rect.height === 0) return;
      statsRef.current.frames += 1;
      statsRef.current.bytes += rect.width * rect.height * 4;
      const q = pendingRectsRef.current;
      // 背压上限：若窗口不可见导致队列积压超过 96 块，仅保留最新帧块
      if (q.length > 96) {
        q.splice(0, q.length - 24);
      }
      q.push(rect);
      if (rafIdRef.current === 0) {
        rafIdRef.current = window.requestAnimationFrame(flushRects);
      }
    });
    // 独立拆分窗口或重新挂载后主动拉取一帧完整远端画面，避免首帧黑屏等待脏矩形
    void invoke("rdp_request_full_frame", { sessionId }).catch(() => {});

    const timer = window.setInterval(() => {
      const { frames, bytes } = statsRef.current;
      statsRef.current = { frames: 0, bytes: 0 };
      onTelemetryRef.current?.({ fps: frames, kbps: Math.round(bytes / 1024) });
    }, 1000);

    return () => {
      unregister();
      if (rafIdRef.current !== 0) {
        window.cancelAnimationFrame(rafIdRef.current);
        rafIdRef.current = 0;
      }
      if (moveTimerRef.current !== 0) {
        window.cancelAnimationFrame(moveTimerRef.current);
        moveTimerRef.current = 0;
      }
      pendingRectsRef.current = [];
      window.clearInterval(timer);
    };
  }, [sessionId, registerFrameHandler]);

  // 远端分辨率变更（含 4 像素对齐）或切回可见标签时，HTML5 Canvas 重设宽高会清空画布；主动拉取完整帧杜绝黑屏
  useEffect(() => {
    if (!visible) return;
    ctxRef.current =
      canvasRef.current?.getContext("2d", { alpha: false, desynchronized: true }) ??
      canvasRef.current?.getContext("2d", { alpha: false }) ??
      null;
    void invoke("rdp_request_full_frame", { sessionId }).catch(() => {});
  }, [sessionId, desktopWidth, desktopHeight, visible]);

  // 红线 #13：300ms 去抖动态请求 MS-RDPEDISP 调整远端分辨率（连接就绪后自动补发一次，宽度 4 像素对齐）
  useEffect(() => {
    const el = containerRef.current;
    if (!el || !visible || !connected) return;
    let debounceTimer: number | undefined;
    const scheduleResize = (widthCss: number, heightCss: number) => {
      if (!visibleRef.current || widthCss < 200 || heightCss < 200) return;
      window.clearTimeout(debounceTimer);
      debounceTimer = window.setTimeout(() => {
        if (!visibleRef.current) return;
        const dpr = window.devicePixelRatio || 1;
        const w = Math.max(200, Math.round(widthCss * dpr)) & ~3;
        const h = Math.max(200, Math.round(heightCss * dpr)) & ~1;
        const scale = clampRdpDesktopScale(dpr);
        const prev = lastSentResizeRef.current;
        if (prev && prev.w === w && prev.h === h && prev.scale === scale) {
          return;
        }
        lastSentResizeRef.current = { w, h, scale };
        void invoke("rdp_resize", { sessionId, width: w, height: h, desktopScale: scale }).catch(() => {});
      }, 300);
    };
    const ro = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      if (rect) scheduleResize(rect.width, rect.height);
    });
    ro.observe(el);
    if (el.clientWidth >= 200 && el.clientHeight >= 200) {
      scheduleResize(el.clientWidth, el.clientHeight);
    }
    return () => {
      window.clearTimeout(debounceTimer);
      ro.disconnect();
    };
  }, [sessionId, visible, connected]);

  // 精准计算 object-contain 实际渲染内容区域，彻底消除上下/左右黑边导致的鼠标坐标偏移
  const toRemoteCoords = useCallback(
    (clientX: number, clientY: number) => {
      const canvas = canvasRef.current;
      if (!canvas || desktopWidth <= 0 || desktopHeight <= 0) return { x: 0, y: 0 };
      const rect = canvas.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return { x: 0, y: 0 };

      const canvasRatio = desktopWidth / desktopHeight;
      const boxRatio = rect.width / rect.height;
      let contentLeft = rect.left;
      let contentTop = rect.top;
      let contentW = rect.width;
      let contentH = rect.height;
      if (boxRatio > canvasRatio) {
        contentW = rect.height * canvasRatio;
        contentLeft = rect.left + (rect.width - contentW) / 2;
      } else if (boxRatio < canvasRatio) {
        contentH = rect.width / canvasRatio;
        contentTop = rect.top + (rect.height - contentH) / 2;
      }

      const x = Math.max(
        0,
        Math.min(desktopWidth - 1, Math.round(((clientX - contentLeft) / Math.max(1, contentW)) * desktopWidth))
      );
      const y = Math.max(
        0,
        Math.min(desktopHeight - 1, Math.round(((clientY - contentTop) / Math.max(1, contentH)) * desktopHeight))
      );
      return { x, y };
    },
    [desktopWidth, desktopHeight]
  );

  // 原生非 passive wheel 监听 + MS-RDPBCGR 9-bit 二补码滚轮编码（向下滚动必须为 512 - delta）
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const onNativeWheel = (e: WheelEvent) => {
      e.preventDefault();
      if (Math.abs(e.deltaY) < 0.01) return;
      const { x, y } = toRemoteCoords(e.clientX, e.clientY);
      const scale =
        e.deltaMode === WheelEvent.DOM_DELTA_LINE
          ? 40
          : e.deltaMode === WheelEvent.DOM_DELTA_PAGE
          ? 120
          : 1;
      const magnitude = Math.min(255, Math.max(1, Math.round(Math.abs(e.deltaY * scale))));
      const signed9 = e.deltaY > 0 ? (512 - magnitude) & 0x01ff : magnitude & 0x00ff;
      const flags = PTR_FLAGS_WHEEL | signed9;
      sendRdpMouseFast(sessionId, flags, x, y);
    };
    canvas.addEventListener("wheel", onNativeWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onNativeWheel);
  }, [sessionId, toRemoteCoords]);

  const buttonFlag = (btn: number) => {
    if (btn === 0) return PTR_FLAGS_BUTTON1;
    if (btn === 2) return PTR_FLAGS_BUTTON2;
    if (btn === 1) return PTR_FLAGS_BUTTON3;
    return 0;
  };

  // 全局 mouseup 兜底：防止在 RDP 中拖选/拖窗滑出画布后松开按键导致远端鼠标永久卡住
  useEffect(() => {
    const onGlobalMouseUp = (e: MouseEvent) => {
      const flag = buttonFlag(e.button);
      if (!flag || !heldButtonsRef.current.has(flag)) return;
      heldButtonsRef.current.delete(flag);
      const { x, y } = toRemoteCoords(e.clientX, e.clientY);
      sendRdpMouseFast(sessionId, flag, x, y);
    };
    window.addEventListener("mouseup", onGlobalMouseUp);
    return () => window.removeEventListener("mouseup", onGlobalMouseUp);
  }, [sessionId, toRemoteCoords]);

  const flushPendingMouseMove = () => {
    if (moveTimerRef.current !== 0) {
      window.cancelAnimationFrame(moveTimerRef.current);
      moveTimerRef.current = 0;
    }
    const pt = pendingMoveRef.current;
    if (pt) {
      pendingMoveRef.current = null;
      sendRdpMouseFast(sessionId, PTR_FLAGS_MOVE, pt.x, pt.y);
    }
  };

  // 帧同步高回报率鼠标合并（每渲染帧零延迟直发 23B 二进制包，点击前立刻冲刷确保落点像素精准）
  const handleMouseMove = (e: React.MouseEvent<HTMLCanvasElement>) => {
    pendingMoveRef.current = toRemoteCoords(e.clientX, e.clientY);
    if (moveTimerRef.current === 0) {
      moveTimerRef.current = window.requestAnimationFrame(flushPendingMouseMove);
    }
  };

  const handleMouseDown = (e: React.MouseEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    moveImeAnchorToClientPoint(e.clientX, e.clientY);
    imeInputRef.current?.focus({ preventScroll: true });
    flushPendingMouseMove();
    const flag = buttonFlag(e.button);
    if (!flag) return;
    heldButtonsRef.current.add(flag);
    const { x, y } = toRemoteCoords(e.clientX, e.clientY);
    sendRdpMouseFast(sessionId, PTR_FLAGS_DOWN | flag, x, y);
  };

  const handleMouseUp = (e: React.MouseEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    flushPendingMouseMove();
    const flag = buttonFlag(e.button);
    if (!flag) return;
    heldButtonsRef.current.delete(flag);
    const { x, y } = toRemoteCoords(e.clientX, e.clientY);
    sendRdpMouseFast(sessionId, flag, x, y);
  };

  const releaseAllHeldKeys = () => {
    if (heldKeysRef.current.size > 0) {
      for (const entry of heldKeysRef.current.values()) {
        const flags = KBD_FLAGS_RELEASE | (entry.extended ? KBD_FLAGS_EXTENDED : 0);
        sendRdpKeyFast(sessionId, flags, entry.code);
      }
      heldKeysRef.current.clear();
    }
    if (heldButtonsRef.current.size > 0) {
      for (const flag of heldButtonsRef.current.values()) {
        sendRdpMouseFast(sessionId, flag, 0, 0);
      }
      heldButtonsRef.current.clear();
    }
  };

  const handleKeyEvent = (e: React.KeyboardEvent<HTMLInputElement>, isDown: boolean) => {
    if (e.nativeEvent.isComposing || e.key === "Process" || e.keyCode === 229) return;
    // 保留裸 F11 给宿主全屏切换
    if (e.code === "F11" && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) return;
    const entry = DOM_CODE_TO_SCANCODE[e.code];
    if (!entry) return;
    e.preventDefault();
    e.stopPropagation();
    if (isDown) {
      heldKeysRef.current.set(e.code, entry);
      if (e.ctrlKey && !e.altKey && !e.shiftKey && e.code === "KeyV") {
        syncLocalClipboardSilent();
      }
    } else {
      heldKeysRef.current.delete(e.code);
    }
    const flags = (isDown ? KBD_FLAGS_DOWN : KBD_FLAGS_RELEASE) | (entry.extended ? KBD_FLAGS_EXTENDED : 0);
    sendRdpKeyFast(sessionId, flags, entry.code);
  };

  const handleCompositionEnd = (e: React.CompositionEvent<HTMLInputElement>) => {
    const text = e.data || e.currentTarget.value;
    if (imeInputRef.current) imeInputRef.current.value = "";
    if (!text) return;
    lastCommittedRef.current = { text, at: performance.now() };
    sendUnicodeText(text);
  };

  const handleImeInput = (e: React.FormEvent<HTMLInputElement>) => {
    const ne = e.nativeEvent as InputEvent;
    if (ne.isComposing) return;
    const val = e.currentTarget.value;
    e.currentTarget.value = "";
    if (
      val &&
      lastCommittedRef.current.text === val &&
      performance.now() - lastCommittedRef.current.at < 80
    ) {
      return;
    }
    // 中文输入法直接上屏的全角标点（，。！？等）不触发 compositionend，走 Unicode 注入
    if (val && /[^\x20-\x7e]/.test(val)) {
      sendUnicodeText(val);
    }
  };

  return (
    <div ref={containerRef} className="relative w-full h-full bg-black flex items-center justify-center overflow-hidden">
      <input
        ref={imeInputRef}
        aria-label="RDP 键盘与中文输入桥"
        style={{ left: 24, top: 24 }}
        className="absolute opacity-0 w-1 h-1 pointer-events-none"
        onFocus={syncLocalClipboardSilent}
        onKeyDown={(e) => handleKeyEvent(e, true)}
        onKeyUp={(e) => handleKeyEvent(e, false)}
        onCompositionEnd={handleCompositionEnd}
        onInput={handleImeInput}
        onBlur={releaseAllHeldKeys}
      />
      <canvas
        ref={canvasRef}
        width={desktopWidth}
        height={desktopHeight}
        className="w-full h-full object-contain cursor-default"
        onContextMenu={(e) => e.preventDefault()}
        onAuxClick={(e) => e.preventDefault()}
        onMouseMove={handleMouseMove}
        onMouseDown={handleMouseDown}
        onMouseUp={handleMouseUp}
      />
    </div>
  );
};
