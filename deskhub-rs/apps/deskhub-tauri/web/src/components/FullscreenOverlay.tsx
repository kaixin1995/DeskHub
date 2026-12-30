import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Camera, ClipboardCopy, Minimize2, Monitor, Pin, PinOff, Terminal, Wifi, X } from "lucide-react";
import {
  COLOR_TAG_DOT,
  type FullscreenBarPosition,
  type FullscreenTriggerMode,
  type SessionTab,
} from "../types";

interface Props {
  active: boolean;
  tabs: SessionTab[];
  activeTabId: string | null;
  position: FullscreenBarPosition;
  triggerMode: FullscreenTriggerMode;
  pinned: boolean;
  onTogglePin: () => void;
  onChangePosition: (pos: FullscreenBarPosition) => void;
  onSelectTab: (id: string) => void;
  onCloseTab?: (id: string) => void;
  onExitFullscreen: () => void;
  onNotify?: (msg: string) => void;
}

/**
 * 红线 #28 根治方案：全屏悬浮切换栏 + 边缘微缩把手 + 键盘快切 HUD (Ctrl+Alt+←/→/1-9)
 * 全部在单 WebView 主窗口内部 DOM 顶层覆盖渲染，零 Airspace 遮挡、最小化自动隐藏零残留、
 * 独立高对比暗色磨砂配色（深/浅双主题均清晰可读）、原生 Flex 支持 top / left / right 三方位切换与防误触延迟！
 */
export const FullscreenOverlay: React.FC<Props> = ({
  active,
  tabs,
  activeTabId,
  position,
  triggerMode,
  pinned,
  onTogglePin,
  onChangePosition,
  onSelectTab,
  onCloseTab,
  onExitFullscreen,
  onNotify,
}) => {
  const [revealed, setRevealed] = useState(false);
  const [hudTabId, setHudTabId] = useState<string | null>(null);
  const hoverTimerRef = useRef<number | undefined>(undefined);
  const hudTimerRef = useRef<number | undefined>(undefined);

  useEffect(() => {
    if (!active) {
      setRevealed(false);
      setHudTabId(null);
      return;
    }

    const onKeyDown = (e: KeyboardEvent) => {
      if (!e.ctrlKey || !e.altKey || tabs.length === 0) return;
      const curIdx = tabs.findIndex((t) => t.id === activeTabId);
      let nextIdx = -1;
      if (e.key === "ArrowRight" || e.key === "`" || e.code === "Backquote") {
        nextIdx = (curIdx + 1) % tabs.length;
      } else if (e.key === "ArrowLeft") {
        nextIdx = (curIdx - 1 + tabs.length) % tabs.length;
      } else if (e.key.toLowerCase() === "k") {
        e.preventDefault();
        e.stopPropagation();
        setRevealed((r) => !r);
        return;
      } else if (e.key >= "1" && e.key <= "9") {
        const idx = Number(e.key) - 1;
        if (idx < tabs.length) nextIdx = idx;
      }
      if (nextIdx >= 0) {
        e.preventDefault();
        e.stopPropagation();
        const target = tabs[nextIdx];
        onSelectTab(target.id);
        setHudTabId(target.id);
        window.clearTimeout(hudTimerRef.current);
        hudTimerRef.current = window.setTimeout(() => setHudTabId(null), 1100);
      }
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => {
      window.removeEventListener("keydown", onKeyDown, { capture: true });
      window.clearTimeout(hoverTimerRef.current);
      window.clearTimeout(hudTimerRef.current);
    };
  }, [active, tabs, activeTabId, onSelectTab]);

  if (!active) return null;

  const isVisible = pinned || revealed;
  const isVertical = position === "left" || position === "right";

  const scheduleShow = () => {
    window.clearTimeout(hoverTimerRef.current);
    hoverTimerRef.current = window.setTimeout(() => setRevealed(true), 140);
  };
  const scheduleHide = () => {
    window.clearTimeout(hoverTimerRef.current);
    hoverTimerRef.current = window.setTimeout(() => setRevealed(false), 320);
  };

  const containerPosClass =
    position === "top"
      ? "top-0 left-1/2 -translate-x-1/2 flex-row rounded-b-xl border-t-0"
      : position === "left"
      ? "left-0 top-1/2 -translate-y-1/2 flex-col rounded-r-xl border-l-0 max-h-[82vh]"
      : "right-0 top-1/2 -translate-y-1/2 flex-col rounded-l-xl border-r-0 max-h-[82vh]";

  const handlePosClass =
    position === "top"
      ? "top-0 left-1/2 -translate-x-1/2 h-2.5 w-28 rounded-b-full"
      : position === "left"
      ? "left-0 top-1/2 -translate-y-1/2 w-2.5 h-28 rounded-r-full"
      : "right-0 top-1/2 -translate-y-1/2 w-2.5 h-28 rounded-l-full";

  const hudTab = hudTabId ? tabs.find((t) => t.id === hudTabId) : null;

  return (
    <>
      {/* 边缘微缩把手 / 隐形热区（支持悬停/点击展开 + 滚轮直接切换上下一台机器，1:1 复刻老版） */}
      {!isVisible && (
        <div
          onMouseEnter={scheduleShow}
          onMouseLeave={() => window.clearTimeout(hoverTimerRef.current)}
          onClick={() => setRevealed(true)}
          onWheel={(e) => {
            if (tabs.length < 2) return;
            const cur = tabs.findIndex((t) => t.id === activeTabId);
            const delta = e.deltaY > 0 ? 1 : -1;
            const next = tabs[(cur + delta + tabs.length) % tabs.length];
            onSelectTab(next.id);
            setHudTabId(next.id);
            window.clearTimeout(hudTimerRef.current);
            hudTimerRef.current = window.setTimeout(() => setHudTabId(null), 1100);
          }}
          className={`fixed z-50 cursor-pointer transition ${handlePosClass} ${
            triggerMode === "handle"
              ? "bg-sky-500/45 hover:bg-sky-400/80 shadow"
              : "bg-transparent"
          }`}
          title="悬停或点击展开切换栏；滚轮直接切换机器"
        />
      )}

      {/* 悬浮切换栏（独立高对比暗色磨砂样式，彻底免疫浅色模式文字变黑） */}
      {isVisible && (
        <div
          onMouseEnter={() => window.clearTimeout(hoverTimerRef.current)}
          onMouseLeave={scheduleHide}
          className={`fixed z-50 flex items-center gap-2 p-2 ku-fs-panel backdrop-blur-md text-xs ${containerPosClass}`}
        >
          <div
            className={`flex gap-1.5 overflow-auto ${
              isVertical ? "flex-col max-h-[62vh] w-48" : "flex-row max-w-[66vw]"
            }`}
          >
            {tabs.map((t, i) => {
              const isAct = t.id === activeTabId;
              return (
                <div
                  key={t.id}
                  onClick={() => onSelectTab(t.id)}
                  className={`flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg cursor-pointer transition shrink-0 ${
                    isAct ? "ku-fs-tab-active font-medium" : "ku-fs-tab"
                  }`}
                >
                  <span className="text-[10px] opacity-80 font-mono">{i + 1}</span>
                  {t.colorTag && COLOR_TAG_DOT[t.colorTag] && (
                    <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${COLOR_TAG_DOT[t.colorTag]}`} />
                  )}
                  {t.protocol === "rdp" ? (
                    <Monitor size={12} className="shrink-0" />
                  ) : t.protocol === "ssh" ? (
                    <Terminal size={12} className="shrink-0" />
                  ) : (
                    <Wifi size={12} className="shrink-0" />
                  )}
                  <span className="truncate max-w-[126px]">{t.title}</span>
                  {onCloseTab && (
                    <button
                      onClick={(e) => {
                        e.stopPropagation();
                        onCloseTab(t.id);
                      }}
                      className="ml-auto p-0.5 rounded hover:bg-white/20 opacity-75 hover:opacity-100"
                      title="关闭会话"
                    >
                      <X size={11} />
                    </button>
                  )}
                </div>
              );
            })}
          </div>

          {(() => {
            const activeTab = tabs.find((t) => t.id === activeTabId) ?? null;
            return (
              <div
                className={`flex items-center gap-1.5 ${
                  isVertical
                    ? "flex-row pt-1.5 border-t ku-fs-divider w-full justify-between"
                    : "pl-2 border-l ku-fs-divider"
                }`}
              >
                <div className="flex items-center gap-1">
                  {activeTab?.protocol === "rdp" && (
                    <>
                      <button
                        onClick={() =>
                          void invoke("rdp_sync_local_clipboard", { sessionId: activeTab.id })
                            .then(() => onNotify?.("已同步本地剪贴板到远端 Windows"))
                            .catch((e) => onNotify?.(`剪贴板同步失败：${String(e)}`))
                        }
                        className="p-1.5 rounded-md ku-fs-btn transition"
                        title="同步本地剪贴板到远端"
                      >
                        <ClipboardCopy size={13} />
                      </button>
                      <button
                        onClick={() =>
                          void invoke<string>("rdp_save_screenshot", { sessionId: activeTab.id })
                            .then((p) => onNotify?.(`RDP 截图已保存：${p}`))
                            .catch((e) => onNotify?.(`截图失败：${String(e)}`))
                        }
                        className="p-1.5 rounded-md ku-fs-btn transition"
                        title="截取当前远端桌面"
                      >
                        <Camera size={13} />
                      </button>
                    </>
                  )}
                  <button
                    onClick={onTogglePin}
                    className={`p-1.5 rounded-md transition ${pinned ? "ku-fs-btn-pinned" : "ku-fs-btn"}`}
                    title={pinned ? "取消钉住" : "钉住悬浮栏"}
                  >
                    {pinned ? <Pin size={13} /> : <PinOff size={13} />}
                  </button>
                  <button
                    onClick={() =>
                      onChangePosition(
                        position === "top" ? "left" : position === "left" ? "right" : "top"
                      )
                    }
                    className="px-2 py-1 rounded-md ku-fs-btn text-[11px] font-medium transition"
                    title="切换悬浮栏位置 (顶/左/右)"
                  >
                    {position === "top" ? "顶" : position === "left" ? "左" : "右"}
                  </button>
                </div>
                <button
                  onClick={onExitFullscreen}
                  className="px-2.5 py-1 rounded-md bg-rose-600 hover:bg-rose-500 text-white font-medium flex items-center gap-1 shadow transition shrink-0"
                  title="退出沉浸全屏 (F11)"
                >
                  <Minimize2 size={12} />
                  <span>退出</span>
                </button>
              </div>
            );
          })()}
        </div>
      )}

      {/* 键盘快切 HUD */}
      {hudTab && (
        <div className="fixed top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 z-50 px-5 py-3 rounded-2xl ku-fs-panel border-sky-400/60 shadow-2xl text-center pointer-events-none">
          <div className="text-xs text-[#38bdf8] uppercase tracking-wider font-semibold">{hudTab.protocol}</div>
          <div className="text-base font-semibold text-white mt-0.5">{hudTab.title}</div>
          <div className="text-xs font-mono text-[#d4d4d8]">{hudTab.host}</div>
        </div>
      )}
    </>
  );
};
