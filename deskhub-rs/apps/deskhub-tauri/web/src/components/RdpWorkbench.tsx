import React, { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertTriangle,
  Camera,
  ChevronDown,
  ClipboardCopy,
  ExternalLink,
  KeyRound,
  Pause,
  Play,
  RefreshCw,
  SlidersHorizontal,
  Wrench,
} from "lucide-react";
import { RdpCanvasPane, type DecodedRdpDirtyRect } from "../RdpCanvasPane";
import { RdpAuthPromptModal } from "./Modals";
import type { SessionTab } from "../types";

interface Props {
  tab: SessionTab;
  visible?: boolean;
  fullscreen?: boolean;
  /** 顶部标题栏控制槽位（仅非全屏且为当前活动会话时传入；全屏下不显示） */
  controlSlotEl?: HTMLDivElement | null;
  registerFrameHandler: (
    sessionId: string,
    handler: (rect: DecodedRdpDirtyRect) => void
  ) => () => void;
  onReconnect: () => void;
  onDetach?: () => void;
  onToggleFullscreen?: () => void;
  onTogglePauseReconnect?: (paused: boolean) => void;
  onNotify?: (msg: string) => void;
}

function formatBandwidth(kbps: number): string {
  if (kbps >= 1024) return `${(kbps / 1024).toFixed(1)} MB/s`;
  return `${kbps} KB/s`;
}

function explainRdpFailure(msg?: string | null): string {
  const raw = (msg ?? "").trim();
  if (!raw) return "远程桌面连接已中断或未能建立。";
  if (raw.includes("ERRCONNECT_LOGON_FAILURE") || raw.includes("AUTHENTICATION")) {
    return "Windows 登录认证失败（用户名、域或密码不正确），请重新输入凭据。";
  }
  if (raw.includes("HYBRID_REQUIRED")) {
    return "目标主机要求网络级身份验证 (NLA)，请点击下方按钮输入 Windows 凭据后连接。";
  }
  if (raw.includes("已取消身份验证")) {
    return "已取消本次身份验证，如需登录请点击下方按钮重新输入凭据。";
  }
  if (raw.includes("DNS") || raw.includes("CONNECT_FAILED") || raw.includes("TIMEOUT")) {
    return "无法到达目标主机，请检查 IP/端口可达性、网络连通性及远程桌面服务状态。";
  }
  return "远程桌面连接失败，可点击下方按钮更换凭据重试或排查网络。";
}

export const RdpWorkbench: React.FC<Props> = ({
  tab,
  visible = true,
  fullscreen = false,
  controlSlotEl = null,
  registerFrameHandler,
  onReconnect,
  onDetach,
  onTogglePauseReconnect,
  onNotify,
}) => {
  const [panelOpen, setPanelOpen] = useState(false);
  const [credModalOpen, setCredModalOpen] = useState(false);
  const [telemetry, setTelemetry] = useState({ fps: 0, kbps: 0 });
  const controlWrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (fullscreen || !controlSlotEl) {
      setPanelOpen(false);
    }
  }, [fullscreen, controlSlotEl]);

  useEffect(() => {
    if (!panelOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPanelOpen(false);
    };
    const onPointerDown = (e: MouseEvent) => {
      if (controlWrapRef.current && !controlWrapRef.current.contains(e.target as Node)) {
        setPanelOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("mousedown", onPointerDown, true);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("mousedown", onPointerDown, true);
    };
  }, [panelOpen]);

  const runMaintenance = async (action: string, label: string) => {
    setPanelOpen(false);
    try {
      await invoke("rdp_send_maintenance", { sessionId: tab.id, action });
      onNotify?.(`已发送远程维护指令：${label}`);
    } catch (e) {
      onNotify?.(`发送失败：${String(e)}`);
    }
  };

  const handleScreenshot = async () => {
    setPanelOpen(false);
    try {
      const path = await invoke<string>("rdp_save_screenshot", { sessionId: tab.id });
      onNotify?.(`RDP 截图已保存：${path}`);
    } catch (e) {
      onNotify?.(`截图失败：${String(e)}`);
    }
  };

  const handleSyncClipboard = async () => {
    setPanelOpen(false);
    try {
      const kind = await invoke<string>("rdp_sync_local_clipboard", {
        sessionId: tab.id,
        onlyIfChanged: false,
      });
      if (kind === "native") {
        onNotify?.("已触发 Windows 原生双向剪贴板同步（支持文本、图片、富文本及文件）");
      } else if (kind === "image") {
        onNotify?.("已同步本地图片剪贴板到远端 Windows (CF_DIB)");
      } else if (kind === "text") {
        onNotify?.("已同步本地文本剪贴板到远端 Windows");
      } else if (kind === "unchanged") {
        onNotify?.("本地剪贴板内容无变化");
      } else {
        onNotify?.("本地剪贴板为空或当前为文件格式，已跳过同步");
      }
    } catch (e) {
      onNotify?.(`剪贴板同步失败：${String(e)}`);
    }
  };

  const statusDotClass =
    tab.state === "Connected"
      ? "bg-emerald-400"
      : tab.state === "Connecting" || tab.state === "Reconnecting"
      ? "bg-amber-400 animate-pulse"
      : "bg-rose-500";

  return (
    <div className="relative w-full h-full flex flex-col bg-black overflow-hidden">
      {/* 自动重连横幅（仅断线重连时出现，正常连接零占高） */}
      {tab.reconnectInfo && tab.state !== "Connected" && (
        <div className="flex items-center justify-between px-3 py-1.5 ku-reconnect-banner text-xs shrink-0 z-30">
          <span>
            连接已断开，将在 {tab.reconnectInfo.delaySecs} 秒后执行第 {tab.reconnectInfo.attempt}/
            {tab.reconnectInfo.maxAttempts} 次自动重连
            {tab.reconnectInfo.paused ? "（已暂停）" : ""}
          </span>
          <div className="flex items-center gap-2">
            <button
              onClick={() => onTogglePauseReconnect?.(!tab.reconnectInfo?.paused)}
              className="px-2 py-0.5 rounded ku-reconnect-btn flex items-center gap-1"
            >
              {tab.reconnectInfo.paused ? <Play size={12} /> : <Pause size={12} />}
              {tab.reconnectInfo.paused ? "恢复" : "暂停"}
            </button>
            <button
              onClick={onReconnect}
              className="px-2 py-0.5 rounded bg-sky-600 hover:bg-sky-500 text-white"
            >
              立即重连
            </button>
          </div>
        </div>
      )}

      {/* 100% 纯净满画布 RDP 舞台（控制入口收纳至顶部标题栏，全屏模式自动隐藏零遮挡） */}
      <div
        className="flex-1 min-h-0 relative"
        onMouseDown={() => {
          if (panelOpen) setPanelOpen(false);
        }}
      >
        <RdpCanvasPane
          sessionId={tab.id}
          desktopWidth={tab.desktopWidth}
          desktopHeight={tab.desktopHeight}
          visible={visible}
          connected={tab.state === "Connected"}
          registerFrameHandler={registerFrameHandler}
          onTelemetryChange={setTelemetry}
        />

        {/* 顶部标题栏控制按钮 + 二级弹出控制面板（通过 Portal 挂载到顶栏 Ctrl+K 左侧，全屏下完全隐藏） */}
        {controlSlotEl &&
          !fullscreen &&
          createPortal(
            <div
              ref={controlWrapRef}
              data-titlebar-control
              onMouseDown={(e) => e.stopPropagation()}
              className="relative flex items-center"
            >
              <button
                onClick={() => setPanelOpen((o) => !o)}
                className={`h-7 px-2.5 rounded-lg text-[11px] font-medium inline-flex items-center gap-1.5 transition ${
                  panelOpen ? "ku-primary-btn shadow-xs" : "ku-chip hover:border-blue-500/50"
                }`}
                title="打开 RDP 状态与控制面板"
              >
                <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${statusDotClass}`} />
                <SlidersHorizontal size={11} className="opacity-85" />
                <span>控制</span>
                <ChevronDown
                  size={11}
                  className={`opacity-80 transition-transform ${panelOpen ? "rotate-180" : ""}`}
                />
              </button>

              {/* RDP 二级弹出控制面板（集中展示状态遥测、剪贴板、截图、维护与拆出操作） */}
              {panelOpen && (
                <div className="absolute top-[34px] right-0 w-[340px] max-w-[92vw] max-h-[80vh] overflow-y-auto rounded-2xl ku-popover shadow-2xl p-3.5 z-50 space-y-3 text-xs">
                  {/* 状态摘要卡 */}
                  <div className="p-2.5 rounded-xl ku-segment-bg space-y-1.5">
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5 min-w-0">
                        <span className={`w-2 h-2 rounded-full shrink-0 ${statusDotClass}`} />
                        <span className="font-semibold truncate">{tab.title}</span>
                      </div>
                      <span className="font-mono text-[10.5px] ku-muted shrink-0">
                        {tab.host}:{tab.port}
                      </span>
                    </div>
                    {tab.state === "Connected" && (
                      <div className="flex items-center justify-between text-[10.5px] font-mono ku-muted pt-0.5 border-t ku-divider">
                        <span>
                          {tab.desktopWidth}×{tab.desktopHeight}
                        </span>
                        <span>
                          {telemetry.fps} updates/s · {formatBandwidth(telemetry.kbps)}
                        </span>
                      </div>
                    )}
                    {tab.statusMessage && (
                      <div className="text-[11px] text-amber-400 break-words leading-snug">
                        {tab.statusMessage}
                      </div>
                    )}
                  </div>

                  {/* 常用操作网格 */}
                  <div className="grid grid-cols-2 gap-1.5">
                    <button
                      onClick={() => void handleSyncClipboard()}
                      className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1.5 font-medium"
                      title="推送本地剪贴板（支持文本与图片 CF_DIB）到远端 Windows"
                    >
                      <ClipboardCopy size={12} /> 同步剪贴板
                    </button>
                    <button
                      onClick={() => void handleScreenshot()}
                      className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1.5 font-medium"
                    >
                      <Camera size={12} /> 桌面截图
                    </button>
                    <button
                      onClick={() => {
                        setPanelOpen(false);
                        onReconnect();
                      }}
                      className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1.5 font-medium"
                    >
                      <RefreshCw size={12} /> 立即重连
                    </button>
                    {onDetach && (
                      <button
                        onClick={() => {
                          setPanelOpen(false);
                          onDetach();
                        }}
                        className="py-1.5 px-2.5 rounded-lg ku-chip hover:opacity-90 flex items-center justify-center gap-1.5 font-medium"
                      >
                        <ExternalLink size={12} /> 拆出独立窗
                      </button>
                    )}
                  </div>

                  {/* 远程维护动作 */}
                  <div className="space-y-1 pt-2 border-t ku-divider">
                    <div className="text-[11px] ku-muted font-medium flex items-center gap-1 px-1 pb-0.5">
                      <Wrench size={11} /> 远程快捷维护
                    </div>
                    <div className="grid grid-cols-2 gap-1.5">
                      <button
                        onClick={() => void runMaintenance("rdpclip", "修复剪贴板 rdpclip")}
                        className="py-1.5 px-2 rounded-lg ku-stage-btn border ku-divider text-left truncate"
                      >
                        修复剪贴板 (rdpclip)
                      </button>
                      <button
                        onClick={() => void runMaintenance("explorer", "重启资源管理器")}
                        className="py-1.5 px-2 rounded-lg ku-stage-btn border ku-divider text-left truncate"
                      >
                        重启资源管理器
                      </button>
                      <button
                        onClick={() => void runMaintenance("taskmgr", "打开任务管理器")}
                        className="py-1.5 px-2 rounded-lg ku-stage-btn border ku-divider text-left truncate"
                      >
                        任务管理器
                      </button>
                      <button
                        onClick={() => void runMaintenance("ctrl_alt_end", "安全界面 Ctrl+Alt+End")}
                        className="py-1.5 px-2 rounded-lg ku-stage-btn border ku-divider text-left truncate"
                      >
                        Ctrl+Alt+End
                      </button>
                    </div>
                    {tab.serverId && (
                      <button
                        onClick={() => {
                          setPanelOpen(false);
                          void invoke("open_external_mstsc", { serverId: tab.serverId }).catch((e) =>
                            onNotify?.(String(e))
                          );
                        }}
                        className="w-full mt-1 py-1.5 px-2.5 rounded-lg ku-chip text-sky-400 hover:opacity-90 font-medium text-center"
                      >
                        使用系统 mstsc.exe 外部打开
                      </button>
                    )}
                  </div>
                </div>
              )}
            </div>,
            controlSlotEl
          )}

        {/* 连接失败态操作浮卡：完整展示错误原因并提供一键输入凭据重连 / 立即重连 / 系统 mstsc 逃生舱 */}
        {tab.state === "Failed" && (
          <div className="absolute inset-0 z-20 flex items-center justify-center bg-black/75 backdrop-blur-[2px] p-4">
            <div className="w-[460px] max-w-full rounded-2xl ku-fs-panel p-5 space-y-3.5 text-xs">
              <div className="flex items-start gap-2.5">
                <AlertTriangle size={18} className="text-amber-400 shrink-0 mt-0.5" />
                <div className="min-w-0 space-y-1">
                  <div className="text-sm font-semibold">
                    {tab.title}（{tab.host}:{tab.port}）连接未成功
                  </div>
                  <div className="opacity-90 leading-relaxed">
                    {explainRdpFailure(tab.statusMessage)}
                  </div>
                </div>
              </div>
              {tab.statusMessage && (
                <div className="px-3 py-2 rounded-lg bg-black/45 border border-white/10 font-mono text-[11px] opacity-85 break-all select-text">
                  {tab.statusMessage}
                </div>
              )}
              <div className="flex flex-wrap items-center justify-end gap-2 pt-1">
                <button
                  onClick={() => setCredModalOpen(true)}
                  className="px-3 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white font-medium flex items-center gap-1.5"
                >
                  <KeyRound size={13} /> 输入凭据连接
                </button>
                <button
                  onClick={onReconnect}
                  className="px-3 py-1.5 rounded-lg ku-fs-btn flex items-center gap-1.5"
                >
                  <RefreshCw size={13} /> 立即重连
                </button>
                {tab.serverId && (
                  <button
                    onClick={() =>
                      void invoke("open_external_mstsc", { serverId: tab.serverId }).catch((e) =>
                        onNotify?.(String(e))
                      )
                    }
                    className="px-3 py-1.5 rounded-lg ku-fs-btn"
                  >
                    系统 mstsc 打开
                  </button>
                )}
              </div>
            </div>
          </div>
        )}
      </div>

      {credModalOpen && (
        <RdpAuthPromptModal
          prompt={{
            sessionId: tab.id,
            serverId: tab.serverId,
            title: tab.title,
            host: tab.host,
            port: tab.port,
            username: "",
            domain: "",
            isGateway: false,
          }}
          onSubmit={({ username, domain, password, saveToServer }) => {
            setCredModalOpen(false);
            void invoke("rdp_reconnect_with_credentials", {
              sessionId: tab.id,
              username,
              domain: domain || null,
              password,
              saveForServerId: saveToServer ? tab.serverId ?? null : null,
            })
              .then(() => {
                onNotify?.(
                  saveToServer
                    ? "凭据已加密保存，正在重新连接远端 Windows..."
                    : "正在使用新凭据重新连接远端 Windows..."
                );
              })
              .catch((err) => onNotify?.(`重连失败：${String(err)}`));
          }}
          onCancel={() => setCredModalOpen(false)}
        />
      )}
    </div>
  );
};
