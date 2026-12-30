import { invoke } from "@tauri-apps/api/core";
import type { DecodedRdpDirtyRect } from "./RdpCanvasPane";

export function decodeBinaryRdpPacket(raw: ArrayBuffer | ArrayBufferView): {
  sessionId: string;
  rect: DecodedRdpDirtyRect;
} | null {
  const buf = ArrayBuffer.isView(raw) ? raw.buffer : raw;
  const offset = ArrayBuffer.isView(raw) ? raw.byteOffset : 0;
  const byteLength = ArrayBuffer.isView(raw) ? raw.byteLength : raw.byteLength;
  if (byteLength < 36) return null;
  const view = new DataView(buf, offset, byteLength);
  const bytes = new Uint8Array(buf, offset, byteLength);
  const hex: string[] = [];
  for (let i = 0; i < 16; i++) {
    hex.push(bytes[i].toString(16).padStart(2, "0"));
  }
  const sessionId = `${hex.slice(0, 4).join("")}-${hex.slice(4, 6).join("")}-${hex
    .slice(6, 8)
    .join("")}-${hex.slice(8, 10).join("")}-${hex.slice(10, 16).join("")}`;
  const x = view.getUint32(16, true);
  const y = view.getUint32(20, true);
  const width = view.getUint32(24, true);
  const height = view.getUint32(28, true);
  const rgba = new Uint8ClampedArray(buf, offset + 36, byteLength - 36);
  return { sessionId, rect: { x, y, width, height, rgba } };
}

export const api = {
  call: <T = unknown>(cmd: string, args?: Record<string, unknown>) =>
    invoke<T>(cmd, args),
};
