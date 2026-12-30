import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import { Search, X } from "lucide-react";

interface Props {
  sessionId: string;
  visible?: boolean;
  registerOutputHandler: (sessionId: string, handler: (text: string) => void) => () => void;
}

export const SshTerminalPane: React.FC<Props> = ({
  sessionId,
  visible = true,
  registerOutputHandler,
}) => {
  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitAddonRef = useRef<FitAddon | null>(null);
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [matchSummary, setMatchSummary] = useState("");
  const matchRowsRef = useRef<number[]>([]);
  const matchIdxRef = useRef(0);

  const runSearch = (query: string, step = 0) => {
    const term = termRef.current;
    if (!term || !query.trim()) {
      matchRowsRef.current = [];
      setMatchSummary("");
      return;
    }
    const q = query.toLowerCase();
    const buf = term.buffer.active;
    const rows: number[] = [];
    for (let y = 0; y < buf.length; y++) {
      const line = buf.getLine(y)?.translateToString(true);
      if (line && line.toLowerCase().includes(q)) rows.push(y);
    }
    matchRowsRef.current = rows;
    if (rows.length === 0) {
      setMatchSummary("0 匹配");
      return;
    }
    if (step === 0) {
      matchIdxRef.current = rows.length - 1;
    } else {
      matchIdxRef.current = (matchIdxRef.current + step + rows.length) % rows.length;
    }
    const targetRow = rows[matchIdxRef.current];
    term.scrollToLine(Math.max(0, targetRow - Math.floor(term.rows / 3)));
    setMatchSummary(`${matchIdxRef.current + 1}/${rows.length}`);
  };

  useEffect(() => {
    const container = hostRef.current;
    if (!container) return;

    const term = new Terminal({
      cursorBlink: true,
      fontFamily: "'Cascadia Mono', Consolas, monospace",
      fontSize: 13,
      theme: {
        background: "#0c0e14",
        foreground: "#e4e4e7",
        cursor: "#38bdf8",
      },
      scrollback: 10000,
    });
    termRef.current = term;

    const fitAddon = new FitAddon();
    fitAddonRef.current = fitAddon;
    term.loadAddon(fitAddon);
    term.open(container);

    let disposed = false;

    const safeFit = () => {
      if (disposed || !visibleRef.current || !container.isConnected) return;
      if (container.clientWidth <= 20 || container.clientHeight <= 20) return;
      try {
        fitAddon.fit();
        if (term.cols >= 10 && term.rows >= 4) {
          void invoke("ssh_resize", { sessionId, cols: term.cols, rows: term.rows }).catch(() => {});
        }
      } catch {
        // WebGL/DOM 渲染器尚未完成首帧度量时忽略，下一帧自动重试
      }
    };

    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => {
        try {
          webgl.dispose();
        } catch {
          // 休眠/多屏切换 WebGL 上下文丢失后自动优雅回落 Canvas 渲染器
        }
      });
      term.loadAddon(webgl);
    } catch {
      // 回落 Canvas 渲染器
    }

    const initRaf = window.requestAnimationFrame(() => {
      safeFit();
      if (visibleRef.current) term.focus();
    });

    // 红线 #17：原生系统剪贴板复制粘贴，彻底绕过 WebView2 网页剪贴板权限静默失败并阻断浏览器二次粘贴；
    // 通过 term.paste() 交给 xterm 统一处理 CRLF 换行规范化与 bracketed paste，再经 onData 进入高危拦截。
    // 同时放行裸 F11 给窗口级沉浸全屏热键，避免终端拦截 F11 转成 ESC[23~。
    term.attachCustomKeyEventHandler((ev) => {
      if (
        ev.type === "keydown" &&
        ev.key === "F11" &&
        !ev.ctrlKey &&
        !ev.altKey &&
        !ev.shiftKey &&
        !ev.metaKey
      ) {
        return false;
      }
      if (ev.type === "keydown" && ev.ctrlKey && ev.shiftKey && ev.code === "KeyV") {
        ev.preventDefault();
        ev.stopPropagation();
        void invoke<string>("read_clipboard")
          .then((text) => {
            if (text && !disposed) {
              term.paste(text);
            }
          })
          .catch(() => {});
        return false;
      }
      if (ev.type === "keydown" && ev.ctrlKey && ev.shiftKey && ev.code === "KeyF") {
        ev.preventDefault();
        ev.stopPropagation();
        setSearchOpen((o) => !o);
        return false;
      }
      if (ev.type === "keydown" && ev.ctrlKey && ev.shiftKey && ev.code === "KeyC") {
        ev.preventDefault();
        ev.stopPropagation();
        const sel = term.getSelection();
        if (sel) {
          void invoke("write_clipboard", { text: sel }).catch(() => {});
        }
        return false;
      }
      return true;
    });

    const onDataDisp = term.onData((data) => {
      void invoke("ssh_input", { sessionId, text: data }).catch(() => {});
    });

    const unregister = registerOutputHandler(sessionId, (chunk) => {
      if (!disposed) term.write(chunk);
    });

    let resizeTimer: number | undefined;
    const ro = new ResizeObserver(() => {
      if (disposed || !visibleRef.current || container.clientWidth <= 20 || container.clientHeight <= 20) return;
      window.clearTimeout(resizeTimer);
      resizeTimer = window.setTimeout(safeFit, 60);
    });
    ro.observe(container);

    return () => {
      disposed = true;
      window.cancelAnimationFrame(initRaf);
      window.clearTimeout(resizeTimer);
      ro.disconnect();
      unregister();
      onDataDisp.dispose();
      termRef.current = null;
      fitAddonRef.current = null;
      try {
        term.dispose();
      } catch {
        // ignore dispose errors during rapid unmount
      }
    };
  }, [sessionId, registerOutputHandler]);

  // 切回可见标签时立即重新度量终端行列、同步 PTY 尺寸并自动聚焦键盘输入
  useEffect(() => {
    if (!visible) return;
    const raf = window.requestAnimationFrame(() => {
      const container = hostRef.current;
      const term = termRef.current;
      const fitAddon = fitAddonRef.current;
      if (!container || !term || !fitAddon || container.clientWidth <= 20 || container.clientHeight <= 20) return;
      try {
        fitAddon.fit();
        if (term.cols >= 10 && term.rows >= 4) {
          void invoke("ssh_resize", { sessionId, cols: term.cols, rows: term.rows }).catch(() => {});
        }
        term.focus();
      } catch {}
    });
    return () => window.cancelAnimationFrame(raf);
  }, [visible, sessionId]);

  const closeSearchAndFocus = () => {
    setSearchOpen(false);
    window.requestAnimationFrame(() => termRef.current?.focus());
  };

  return (
    <div className="relative w-full h-full bg-[#0c0e14] overflow-hidden">
      {searchOpen && (
        <div className="absolute top-2 right-3 z-20 flex items-center gap-1.5 px-2.5 py-1 rounded-lg ku-canvas-hud shadow-xl text-xs">
          <Search size={12} className="text-[#38bdf8]" />
          <input
            autoFocus
            value={searchQuery}
            onChange={(e) => {
              setSearchQuery(e.target.value);
              runSearch(e.target.value, 0);
            }}
            onKeyDown={(e) => {
              if (e.key === "Escape") closeSearchAndFocus();
              if (e.key === "Enter") runSearch(searchQuery, e.shiftKey ? -1 : 1);
            }}
            placeholder="搜索终端历史 (Ctrl+Shift+F)..."
            className="w-44 bg-transparent text-[#f4f4f5] placeholder:text-[#a1a1aa] outline-none"
          />
          {matchSummary && <span className="font-mono text-[10px] text-[#d4d4d8]">{matchSummary}</span>}
          <button
            onClick={() => runSearch(searchQuery, -1)}
            className="px-1.5 py-0.5 rounded hover:bg-white/15 text-[#f4f4f5]"
            title="上一个"
          >
            ↑
          </button>
          <button
            onClick={() => runSearch(searchQuery, 1)}
            className="px-1.5 py-0.5 rounded hover:bg-white/15 text-[#f4f4f5]"
            title="下一个"
          >
            ↓
          </button>
          <button
            onClick={closeSearchAndFocus}
            className="p-0.5 rounded hover:bg-white/15 text-[#d4d4d8]"
          >
            <X size={12} />
          </button>
        </div>
      )}
      <div
        ref={hostRef}
        className="w-full h-full overflow-hidden p-1"
        onContextMenu={(e) => {
          e.preventDefault();
          void invoke<string>("read_clipboard")
            .then((text) => {
              if (text && termRef.current) {
                termRef.current.paste(text);
                termRef.current.focus();
              }
            })
            .catch(() => {});
        }}
      />
    </div>
  );
};
