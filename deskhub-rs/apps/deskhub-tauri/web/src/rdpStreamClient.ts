/**
 * 桌面端 RDP 本地高速二进制 WebSocket 客户端：
 * - 下行：直收 36B 头 + RGBA 二进制帧并分发给对应 `sessionId` 的渲染回调（零 Tauri Channel `eval+fetch` 往返）；
 * - 上行：23B 定长二进制包直发鼠标 / 扫描码 / Unicode，零 JSON 解析与 HTTP IPC 往返；
 * - 若连接未建立或运行在浏览器 Web 模式，自动无缝回退到常规 Tauri `invoke` / Channel 通道。
 */

import { invoke } from "@tauri-apps/api/core";
import { decodeBinaryRdpPacket } from "./api";
import type { DecodedRdpDirtyRect } from "./RdpCanvasPane";

const OP_MOUSE = 1;
const OP_KEY = 2;
const OP_UNICODE = 3;

const uuidBytesCache = new Map<string, Uint8Array>();

function uuidToBytes16(uuid: string): Uint8Array | null {
  const cached = uuidBytesCache.get(uuid);
  if (cached) return cached;
  const hex = uuid.replace(/-/g, "");
  if (hex.length !== 32) return null;
  const out = new Uint8Array(16);
  for (let i = 0; i < 16; i++) {
    const byte = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    if (Number.isNaN(byte)) return null;
    out[i] = byte;
  }
  if (uuidBytesCache.size > 64) {
    uuidBytesCache.clear();
  }
  uuidBytesCache.set(uuid, out);
  return out;
}

const reusableInputBuf = new ArrayBuffer(23);
const reusableInputU8 = new Uint8Array(reusableInputBuf);
const reusableInputDv = new DataView(reusableInputBuf);

let activeWs: WebSocket | null = null;
let desiredRunning = false;
let retryTimer: number | null = null;
let frameSink: ((sessionId: string, rect: DecodedRdpDirtyRect) => void) | null = null;

/** 启动桌面端本地 RDP 高速 WebSocket 流（浏览器 Web 模式后端返回 null 自动静默跳过）。 */
export function startDesktopRdpStream(
  onFrame: (sessionId: string, rect: DecodedRdpDirtyRect) => void
): () => void {
  frameSink = onFrame;
  desiredRunning = true;

  const connectOnce = async () => {
    if (!desiredRunning) return;
    if (activeWs && (activeWs.readyState === WebSocket.OPEN || activeWs.readyState === WebSocket.CONNECTING)) {
      return;
    }
    try {
      const ep = await invoke<{ wsUrl: string } | null>("get_rdp_stream_endpoint");
      if (!desiredRunning || !ep?.wsUrl) return;
      const ws = new WebSocket(ep.wsUrl);
      ws.binaryType = "arraybuffer";
      activeWs = ws;

      ws.onmessage = (ev) => {
        if (!(ev.data instanceof ArrayBuffer) || !frameSink) return;
        const decoded = decodeBinaryRdpPacket(ev.data);
        if (!decoded) return;
        frameSink(decoded.sessionId, decoded.rect);
      };

      ws.onclose = () => {
        if (activeWs === ws) activeWs = null;
        if (!desiredRunning) return;
        if (retryTimer !== null) window.clearTimeout(retryTimer);
        retryTimer = window.setTimeout(() => {
          retryTimer = null;
          void connectOnce();
        }, 800);
      };

      ws.onerror = () => {
        // onclose handles backoff reconnect
      };
    } catch {
      // 非桌面模式或未就绪时回退 Channel，不报错
    }
  };

  void connectOnce();

  return () => {
    desiredRunning = false;
    frameSink = null;
    if (retryTimer !== null) {
      window.clearTimeout(retryTimer);
      retryTimer = null;
    }
    if (activeWs) {
      try {
        activeWs.close();
      } catch {
        // ignore
      }
      activeWs = null;
    }
  };
}

function trySendBinaryInput(op: number, sessionId: string, flags: number, a1: number, a2: number): boolean {
  const ws = activeWs;
  if (!ws || ws.readyState !== WebSocket.OPEN) return false;
  const sidBytes = uuidToBytes16(sessionId);
  if (!sidBytes) return false;
  reusableInputU8[0] = op;
  reusableInputU8.set(sidBytes, 1);
  reusableInputDv.setUint16(17, flags & 0xffff, true);
  reusableInputDv.setUint16(19, a1 & 0xffff, true);
  reusableInputDv.setUint16(21, a2 & 0xffff, true);
  try {
    ws.send(reusableInputU8);
    return true;
  } catch {
    return false;
  }
}

export function sendRdpMouseFast(sessionId: string, flags: number, x: number, y: number): void {
  if (trySendBinaryInput(OP_MOUSE, sessionId, flags, x, y)) return;
  void invoke("rdp_mouse", { sessionId, flags, x, y }).catch(() => {});
}

export function sendRdpKeyFast(sessionId: string, flags: number, scancode: number): void {
  if (trySendBinaryInput(OP_KEY, sessionId, flags, scancode, 0)) return;
  void invoke("rdp_key", { sessionId, flags, scancode }).catch(() => {});
}

export function sendRdpUnicodeFast(sessionId: string, flags: number, codepoint: number): void {
  if (trySendBinaryInput(OP_UNICODE, sessionId, flags, codepoint, 0)) return;
  void invoke("rdp_unicode", { sessionId, flags, codepoint }).catch(() => {});
}
