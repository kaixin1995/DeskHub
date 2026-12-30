import React, { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  Activity,
  AlertTriangle,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Download,
  ExternalLink,
  FileCode2,
  Folder,
  FolderPlus,
  HardDrive,
  KeyRound,
  Maximize2,
  Pencil,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Send,
  Shield,
  ShieldAlert,
  Square,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { SshTerminalPane } from "../SshTerminalPane";
import { SshAuthPromptModal } from "./Modals";
import {
  buildWebSftpDownloadUrl,
  isWebBrowserMode,
  uploadFileToRemoteSftpViaWeb,
} from "../web/webBridge";
import type {
  AgentEvent,
  ApprovalRequest,
  FileRollbackRecord,
  HostSystemInfo,
  QuickCommand,
  SafetyMode,
  SessionTab,
  SftpDirListing,
  SftpTransferProgress,
  SshResourceFrame,
} from "../types";

interface AiUiMessage {
  id: string;
  role: "user" | "assistant";
  content: string;
  reasoning?: string;
  tools?: Array<{
    callId: string;
    toolName: string;
    arguments: string;
    done: boolean;
    success?: boolean;
    outputPreview?: string;
    rollbackId?: string | null;
    unifiedDiff?: string | null;
  }>;
}

interface Props {
  tab: SessionTab;
  visible?: boolean;
  fullscreen?: boolean;
  registerOutputHandler: (sessionId: string, handler: (text: string) => void) => () => void;
  registerAgentHandler: (sessionId: string, handler: (ev: AgentEvent) => void) => () => void;
  cwd: string;
  hostInfo?: HostSystemInfo | null;
  resourceHistory: SshResourceFrame[];
  transfers: SftpTransferProgress[];
  defaultSafetyMode?: SafetyMode;
  onReconnect?: () => void;
  onDetach?: () => void;
  onToggleFullscreen?: () => void;
  onNotify?: (msg: string) => void;
}

const Sparkline: React.FC<{ values: number[]; max?: number; stroke: string }> = ({
  values,
  max = 100,
  stroke,
}) => {
  const w = 180;
  const h = 36;
  const data = values.length > 1 ? values : [0, values[0] ?? 0];
  const top = Math.max(max, ...data, 1);
  const pts = data
    .map((v, i) => {
      const x = (i / Math.max(1, data.length - 1)) * w;
      const y = h - (Math.min(top, Math.max(0, v)) / top) * (h - 4) - 2;
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(" ");
  return (
    <svg viewBox={`0 0 ${w} ${h}`} className="w-full h-9 overflow-visible">
      <polyline fill="none" stroke={stroke} strokeWidth="1.6" points={pts} />
    </svg>
  );
};

function fmtBytes(b: number): string {
  if (b < 1024) return `${Math.round(b)} B`;
  if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KB`;
  if (b < 1024 * 1024 * 1024) return `${(b / 1024 / 1024).toFixed(1)} MB`;
  return `${(b / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

/**
 * 完整四区 Linux SSH 运维工作台（§6 P3）：
 * 左栏：无 Agent 资源监控折线图 + 主机信息卡 + 两级快捷命令
 * 中栏：单 WebView xterm.js WebGL 终端 + OSC 7 路径显示
 * 底栏：双栏 SFTP（本地 + 远端）拖拽/上传下载/进度取消/一键交 AI 审计
 * 右栏：ZCode 风格 Pi AI 运维面板（安全模式、流式 Markdown 防溢出红线 #26、折叠工具卡、Diff 审批、一键回滚、Steer/Abort、导出报告）
 */
export const SshWorkbench: React.FC<Props> = ({
  tab,
  visible = true,
  fullscreen = false,
  registerOutputHandler,
  registerAgentHandler,
  cwd,
  hostInfo,
  resourceHistory,
  transfers,
  defaultSafetyMode = "copilot",
  onReconnect,
  onDetach,
  onToggleFullscreen,
  onNotify,
}) => {
  const rootRef = useRef<HTMLDivElement>(null);
  const [compactMode, setCompactMode] = useState(false);
  const [showLeft, setShowLeft] = useState(true);
  const [showBottom, setShowBottom] = useState(true);
  const [showRight, setShowRight] = useState(true);
  const [sshCredOpen, setSshCredOpen] = useState(false);
  const showLeftRef = useRef(showLeft);
  const showRightRef = useRef(showRight);
  showLeftRef.current = showLeft;
  showRightRef.current = showRight;
  const savedWideRef = useRef<{ left: boolean; right: boolean } | null>(null);

  // 分屏窄窗自适应：宽度 < 920px 时自动收起左右辅助栏防止终端与 AI 面板互相挤压裁剪（包括首次窄屏挂载）
  useEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    let prevCompact = false;
    const applyWidth = (w: number) => {
      if (w <= 0) return;
      const nowCompact = w < 920;
      if (nowCompact !== prevCompact) {
        prevCompact = nowCompact;
        setCompactMode(nowCompact);
        if (nowCompact) {
          if (!savedWideRef.current) {
            savedWideRef.current = { left: showLeftRef.current, right: showRightRef.current };
          }
          setShowLeft(false);
          setShowRight(false);
        } else if (savedWideRef.current) {
          const restored = savedWideRef.current;
          savedWideRef.current = null;
          setShowLeft(restored.left);
          setShowRight(restored.right);
        }
      }
    };
    applyWidth(el.clientWidth);
    const ro = new ResizeObserver((entries) => {
      applyWidth(entries[0]?.contentRect.width ?? 0);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // 快捷命令
  const [quickCommands, setQuickCommands] = useState<QuickCommand[]>([]);
  const [addingQuick, setAddingQuick] = useState(false);
  const [newQcName, setNewQcName] = useState("");
  const [newQcCmd, setNewQcCmd] = useState("");

  // SFTP 双栏状态
  const [localDir, setLocalDir] = useState<SftpDirListing>({ cwd: "", entries: [] });
  const [remoteDir, setRemoteDir] = useState<SftpDirListing>({ cwd: "/", entries: [] });
  const [sftpLoading, setSftpLoading] = useState(false);
  const [sftpErr, setSftpErr] = useState<string | null>(null);

  // Pi AI 运维面板状态
  const [safetyMode, setSafetyMode] = useState<SafetyMode>(defaultSafetyMode);
  const syncedSafetyRef = useRef(false);
  const [aiMessages, setAiMessages] = useState<AiUiMessage[]>([]);
  const [aiInput, setAiInput] = useState("");
  const [aiRunning, setAiRunning] = useState(false);
  const [approvalQueue, setApprovalQueue] = useState<ApprovalRequest[]>([]);
  const pendingApproval = approvalQueue[0] ?? null;
  const [rollbacks, setRollbacks] = useState<FileRollbackRecord[]>([]);
  const [tokenUsage, setTokenUsage] = useState({ used: 0, limit: 128000 });
  const [expandedTools, setExpandedTools] = useState<Record<string, boolean>>({});
  const aiScrollRef = useRef<HTMLDivElement>(null);

  const loadQuickCommands = useCallback(async () => {
    try {
      const list = await invoke<QuickCommand[]>("list_quick_commands", {
        serverId: tab.serverId ?? null,
      });
      setQuickCommands(list);
    } catch {}
  }, [tab.serverId]);

  const refreshLocal = useCallback(async (path: string) => {
    try {
      const res = await invoke<SftpDirListing>("sftp_list_local_dir", { path });
      setLocalDir(res);
      setSftpErr(null);
    } catch (e) {
      setSftpErr(String(e));
    }
  }, []);

  const refreshRemote = useCallback(
    async (path: string) => {
      if (tab.state !== "Connected") return;
      setSftpLoading(true);
      setSftpErr(null);
      try {
        const res = await invoke<SftpDirListing>("sftp_list_dir", {
          sessionId: tab.id,
          path,
        });
        setRemoteDir(res);
      } catch (e) {
        setSftpErr(String(e));
      } finally {
        setSftpLoading(false);
      }
    },
    [tab.id, tab.state]
  );

  useEffect(() => {
    void loadQuickCommands();
    void refreshLocal("");
  }, [loadQuickCommands, refreshLocal]);

  const hydratedAiRef = useRef<string | null>(null);

  useEffect(() => {
    if (tab.state === "Connected") {
      void refreshRemote(!cwd || cwd === "~" ? "." : cwd);
      if (!syncedSafetyRef.current && defaultSafetyMode !== "copilot") {
        syncedSafetyRef.current = true;
        void invoke("ai_set_safety_mode", {
          sessionId: tab.id,
          mode: defaultSafetyMode,
        }).catch(() => {});
      }
      if (hydratedAiRef.current !== tab.id) {
        hydratedAiRef.current = tab.id;
        void invoke<
          [
            {
              transcript?: Array<{ role: string; content?: string | null }>;
            },
            FileRollbackRecord[],
            SafetyMode
          ]
        >("ai_get_snapshot", { sessionId: tab.id })
          .then(([persisted, rbs, mode]) => {
            setRollbacks(rbs ?? []);
            if (mode) {
              syncedSafetyRef.current = true;
              setSafetyMode(mode);
            }
            const restored: AiUiMessage[] = [];
            for (const m of persisted?.transcript ?? []) {
              if ((m.role === "user" || m.role === "assistant") && m.content?.trim()) {
                restored.push({
                  id: `hist-${restored.length}-${m.role}`,
                  role: m.role,
                  content: m.content,
                });
              }
            }
            if (restored.length > 0) {
              setAiMessages((prev) => (prev.length === 0 ? restored.slice(-80) : prev));
            }
          })
          .catch(() => {});
      }
    }
  }, [tab.state, tab.id, cwd, refreshRemote, defaultSafetyMode]);

  // 订阅后端 Pi AgentEvent 流（rAF 节流合批流式文本增量，避免 200 tok/s 下高频整树重渲染；红线 #26）
  useEffect(() => {
    const pendingDeltas = new Map<string, { content: string; reasoning: string }>();
    const needsParagraphBreak = new Set<string>();
    let deltaRaf = 0;

    const flushDeltas = () => {
      deltaRaf = 0;
      if (pendingDeltas.size === 0) return;
      const batch = new Map(pendingDeltas);
      pendingDeltas.clear();
      setAiMessages((prev) =>
        prev.map((m) => {
          const d = batch.get(m.id);
          if (!d) return m;
          let nextContent = m.content;
          if (d.content) {
            if (needsParagraphBreak.has(m.id)) {
              needsParagraphBreak.delete(m.id);
              if (
                nextContent.trim().length > 0 &&
                !nextContent.endsWith("\n") &&
                !d.content.startsWith("\n")
              ) {
                nextContent += "\n\n";
              }
            }
            nextContent += d.content;
          }
          return {
            ...m,
            content: nextContent,
            reasoning: d.reasoning ? (m.reasoning ?? "") + d.reasoning : m.reasoning,
          };
        })
      );
    };

    const enqueueDelta = (runId: string, field: "content" | "reasoning", delta: string) => {
      const cur = pendingDeltas.get(runId) ?? { content: "", reasoning: "" };
      cur[field] += delta;
      pendingDeltas.set(runId, cur);
      if (deltaRaf === 0) {
        deltaRaf = window.requestAnimationFrame(flushDeltas);
      }
    };

    const unregister = registerAgentHandler(tab.id, (ev) => {
      switch (ev.kind) {
        case "turnStarted":
          flushDeltas();
          needsParagraphBreak.delete(ev.runId);
          setAiRunning(true);
          setApprovalQueue([]);
          setAiMessages((prev) => [
            ...prev.slice(-80),
            { id: ev.runId, role: "assistant", content: "", reasoning: "", tools: [] },
          ]);
          break;
        case "reasoningDelta":
          enqueueDelta(ev.runId, "reasoning", ev.delta);
          break;
        case "contentDelta":
          enqueueDelta(ev.runId, "content", ev.delta);
          break;
        case "toolStarted":
          flushDeltas();
          setAiMessages((prev) =>
            prev.map((m) =>
              m.id === ev.runId
                ? {
                    ...m,
                    tools: [
                      ...(m.tools ?? []),
                      {
                        callId: ev.callId,
                        toolName: ev.toolName,
                        arguments: ev.arguments,
                        done: false,
                      },
                    ],
                  }
                : m
            )
          );
          break;
        case "toolFinished":
          flushDeltas();
          needsParagraphBreak.add(ev.runId);
          setAiMessages((prev) =>
            prev.map((m) =>
              m.id === ev.runId
                ? {
                    ...m,
                    tools: (m.tools ?? []).map((t) =>
                      t.callId === ev.callId
                        ? {
                            ...t,
                            done: true,
                            success: ev.success,
                            outputPreview: ev.outputPreview,
                            rollbackId: ev.rollbackId,
                            unifiedDiff: ev.unifiedDiff,
                          }
                        : t
                    ),
                  }
                : m
            )
          );
          if (ev.rollbackId) {
            void invoke<[unknown, FileRollbackRecord[], SafetyMode]>("ai_get_snapshot", {
              sessionId: tab.id,
            })
              .then(([, rbs]) => setRollbacks(rbs))
              .catch(() => {});
          }
          break;
        case "approvalRequired":
          flushDeltas();
          setApprovalQueue((prev) =>
            prev.some((a) => a.approvalId === ev.request.approvalId)
              ? prev
              : [...prev, ev.request]
          );
          break;
        case "usageUpdated":
          setTokenUsage({ used: ev.usedTokens, limit: ev.contextWindow });
          break;
        case "contextCompacted":
          onNotify?.(`AI 上下文已自动压缩（${ev.beforeTokens} → ${ev.afterTokens} tokens）`);
          break;
        case "toolsFallbackActivated":
          onNotify?.("当前模型不支持原生 Tools，已自动降级为 ```run 诊断模式");
          break;
        case "turnFinished":
          flushDeltas();
          needsParagraphBreak.delete(ev.runId);
          setAiRunning(false);
          setApprovalQueue([]);
          if (ev.error) {
            setAiMessages((prev) =>
              prev.map((m) =>
                m.id === ev.runId
                  ? { ...m, content: m.content + `\n\n> 错误：${ev.error}` }
                  : m
              )
            );
          }
          break;
      }
    });

    return () => {
      unregister();
      if (deltaRaf !== 0) {
        window.cancelAnimationFrame(deltaRaf);
      }
    };
  }, [tab.id, registerAgentHandler, onNotify]);

  useEffect(() => {
    if (aiScrollRef.current) {
      aiScrollRef.current.scrollTop = aiScrollRef.current.scrollHeight;
    }
  }, [aiMessages, pendingApproval]);

  const sendAiPrompt = async (overridePrompt?: string) => {
    const text = (overridePrompt ?? aiInput).trim();
    if (!text) return;
    if (!overridePrompt) setAiInput("");

    if (aiRunning) {
      try {
        await invoke("ai_steer", { sessionId: tab.id, message: text });
        setAiMessages((prev) => [
          ...prev,
          { id: `steer-${Date.now()}`, role: "user", content: `[插话引导] ${text}` },
        ]);
      } catch (e) {
        onNotify?.(`插话引导失败：${String(e)}`);
      }
      return;
    }

    setAiMessages((prev) => [
      ...prev.slice(-80),
      { id: `user-${Date.now()}`, role: "user", content: text },
    ]);
    try {
      await invoke("ai_send_prompt", { sessionId: tab.id, prompt: text });
    } catch (e) {
      setAiRunning(false);
      onNotify?.(String(e));
    }
  };

  const handleSaveQuickCommand = async () => {
    if (!newQcName.trim() || !newQcCmd.trim()) return;
    try {
      const updated = await invoke<QuickCommand[]>("upsert_quick_command", {
        command: {
          id: crypto.randomUUID(),
          serverId: tab.serverId ?? null,
          name: newQcName.trim(),
          command: newQcCmd.trim(),
          autoEnter: true,
          category: "自定义",
        },
      });
      setQuickCommands(updated);
      setNewQcName("");
      setNewQcCmd("");
      setAddingQuick(false);
    } catch (e) {
      onNotify?.(`保存快捷命令失败：${String(e)}`);
    }
  };

  const handleDeleteQuickCommand = async (id: string) => {
    try {
      const updated = await invoke<QuickCommand[]>("delete_quick_command", {
        id,
        serverId: tab.serverId ?? null,
      });
      setQuickCommands(updated);
    } catch (e) {
      onNotify?.(`删除快捷命令失败：${String(e)}`);
    }
  };

  const handleUploadFromLocal = async (localPath: string, name: string) => {
    const target = `${remoteDir.cwd.replace(/\/+$/, "")}/${name}`;
    try {
      await invoke("sftp_upload", { sessionId: tab.id, localPath, remotePath: target });
      onNotify?.(`上传完成：${name}`);
      void refreshRemote(remoteDir.cwd);
    } catch (e) {
      onNotify?.(`上传失败：${String(e)}`);
    }
  };

  useEffect(() => {
    if (tab.state !== "Connected") return;
    void invoke("ssh_set_monitor_enabled", { sessionId: tab.id, enabled: showLeft }).catch(() => {});
  }, [tab.id, tab.state, showLeft]);

  const webUploadInputRef = useRef<HTMLInputElement>(null);
  const [webUploading, setWebUploading] = useState(false);

  const handleWebUploadFiles = async (files: FileList | null) => {
    if (!files || files.length === 0) return;
    setWebUploading(true);
    let okCount = 0;
    try {
      for (const file of Array.from(files)) {
        try {
          await uploadFileToRemoteSftpViaWeb(tab.id, remoteDir.cwd, file);
          okCount += 1;
        } catch (err) {
          onNotify?.(`上传 ${file.name} 失败：${String(err)}`);
        }
      }
      if (okCount > 0) {
        onNotify?.(`已上传 ${okCount} 个文件至 ${remoteDir.cwd}`);
        void refreshRemote(remoteDir.cwd);
      }
    } finally {
      setWebUploading(false);
      if (webUploadInputRef.current) webUploadInputRef.current.value = "";
    }
  };

  const handleDownloadToLocal = async (remotePath: string, name: string) => {
    if (isWebBrowserMode()) {
      const a = document.createElement("a");
      a.href = buildWebSftpDownloadUrl(tab.id, remotePath);
      a.download = name;
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      onNotify?.(`正在通过浏览器下载：${name}`);
      return;
    }
    const base = localDir.cwd.replace(/[\\/]+$/, "");
    if (!base || base === "__DRIVES__") {
      onNotify?.("请先在左侧选择一个具体的本地目录再执行下载");
      return;
    }
    const target = `${base}\\${name}`;
    try {
      await invoke("sftp_download", { sessionId: tab.id, remotePath, localPath: target });
      onNotify?.(`下载完成：${target}`);
      void refreshLocal(localDir.cwd);
    } catch (e) {
      onNotify?.(`下载失败：${String(e)}`);
    }
  };

  const latestFrame = resourceHistory[resourceHistory.length - 1];
  const usagePct = Math.min(100, Math.round((tokenUsage.used / Math.max(1, tokenUsage.limit)) * 100));

  return (
    <div ref={rootRef} className="w-full h-full flex flex-col bg-zinc-950 text-zinc-200 overflow-hidden">
      {/* 顶部工作台工具条（全屏模式自动隐藏，杜绝顶部白条） */}
      {!fullscreen && (
        <div className="flex items-center justify-between gap-2 px-2.5 py-1 bg-zinc-900 border-b border-zinc-800 text-xs shrink-0">
        <div className="flex items-center gap-2 min-w-0">
          <span
            className={`w-2 h-2 rounded-full shrink-0 ${
              tab.state === "Connected"
                ? "bg-emerald-400"
                : tab.state === "Connecting"
                ? "bg-amber-400 animate-pulse"
                : "bg-rose-500"
            }`}
          />
          <span className="font-medium truncate">{tab.title}</span>
          <span className="text-zinc-500 font-mono text-[11px] truncate">
            {tab.host}:{tab.port}
          </span>
          <span className="px-1.5 py-0.5 rounded bg-zinc-800 text-zinc-400 font-mono text-[11px] truncate max-w-[200px]">
            {cwd || "~"}
          </span>
          {tab.statusMessage && tab.state !== "Connected" && (
            <span
              className="text-amber-300 text-[11px] truncate max-w-[260px]"
              title={tab.statusMessage}
            >
              · {tab.statusMessage}
            </span>
          )}
        </div>

        <div className="flex items-center gap-1 shrink-0 whitespace-nowrap">
          <button
            onClick={() => {
              setShowLeft((v) => {
                const next = !v;
                if (next && compactMode) setShowRight(false);
                return next;
              });
            }}
            className={`px-2 py-0.5 rounded text-[11px] flex items-center gap-1 ${
              showLeft ? "bg-sky-500/20 text-sky-300" : "hover:bg-zinc-800 text-zinc-400"
            }`}
          >
            <Activity size={12} /> 监控
          </button>
          <button
            onClick={() => setShowBottom((v) => !v)}
            className={`px-2 py-0.5 rounded text-[11px] flex items-center gap-1 ${
              showBottom ? "bg-sky-500/20 text-sky-300" : "hover:bg-zinc-800 text-zinc-400"
            }`}
          >
            <HardDrive size={12} /> SFTP
          </button>
          <button
            onClick={() => {
              setShowRight((v) => {
                const next = !v;
                if (next && compactMode) setShowLeft(false);
                return next;
              });
            }}
            className={`px-2 py-0.5 rounded text-[11px] flex items-center gap-1 ${
              showRight ? "bg-violet-500/20 text-violet-300" : "hover:bg-zinc-800 text-zinc-400"
            }`}
          >
            <Bot size={12} /> AI 运维
          </button>
          {onReconnect && (
            <button onClick={onReconnect} className="p-1 rounded hover:bg-zinc-800 text-zinc-400" title="立即重连 SSH">
              <RefreshCw size={13} />
            </button>
          )}
          {onDetach && (
            <button onClick={onDetach} className="p-1 rounded hover:bg-zinc-800 text-zinc-400" title="拆出独立窗口">
              <ExternalLink size={13} />
            </button>
          )}
          {onToggleFullscreen && (
            <button onClick={onToggleFullscreen} className="p-1 rounded hover:bg-zinc-800 text-zinc-400" title="全屏">
              <Maximize2 size={13} />
            </button>
          )}
        </div>
        </div>
      )}

      {/* 主四区内容 */}
      <div className="flex-1 min-h-0 flex overflow-hidden">
        {/* 左栏：资源监控实时折线图 + 快捷命令 */}
        {showLeft && (
          <aside className="w-56 shrink-0 border-r border-zinc-800 bg-zinc-900/60 flex flex-col overflow-y-auto p-2.5 gap-3 text-xs">
            <div className="space-y-2">
              <div className="text-[11px] font-semibold text-zinc-400 uppercase tracking-wider">
                主机状态
              </div>
              {hostInfo ? (
                <div className="rounded-lg bg-zinc-950/80 border border-zinc-800 p-2 space-y-0.5 text-[11px]">
                  <div className="font-medium text-zinc-200 truncate">{hostInfo.hostname}</div>
                  <div className="text-zinc-400 truncate">{hostInfo.osName}</div>
                  <div className="text-zinc-500 font-mono">
                    {hostInfo.cpuCores}C · {hostInfo.arch} · {hostInfo.uptimeText}
                  </div>
                </div>
              ) : (
                <div className="text-[11px] text-zinc-500">等待无 Agent 探针回传...</div>
              )}

              <div className="rounded-lg bg-zinc-950/80 border border-zinc-800 p-2 space-y-1">
                <div className="flex justify-between text-[11px]">
                  <span className="text-zinc-400">CPU</span>
                  <span className="font-mono text-sky-400">
                    {(latestFrame?.cpuPercent ?? 0).toFixed(1)}%
                  </span>
                </div>
                <Sparkline values={resourceHistory.map((f) => f.cpuPercent)} stroke="#38bdf8" />
              </div>

              <div className="rounded-lg bg-zinc-950/80 border border-zinc-800 p-2 space-y-1">
                <div className="flex justify-between text-[11px]">
                  <span className="text-zinc-400">内存</span>
                  <span className="font-mono text-emerald-400">
                    {latestFrame
                      ? `${latestFrame.memUsedMb}/${latestFrame.memTotalMb}M`
                      : "-"}
                  </span>
                </div>
                <Sparkline values={resourceHistory.map((f) => f.memPercent)} stroke="#34d399" />
              </div>

              <div className="rounded-lg bg-zinc-950/80 border border-zinc-800 p-2 space-y-1 text-[11px]">
                <div className="flex justify-between">
                  <span className="text-zinc-400">网络</span>
                  <span className="font-mono text-amber-300">
                    ↓{fmtBytes(latestFrame?.netRxBytesPerSec ?? 0)}/s
                  </span>
                </div>
                <div className="flex justify-between">
                  <span className="text-zinc-500">磁盘 /</span>
                  <span className="font-mono text-zinc-300">
                    {(latestFrame?.diskPercent ?? 0).toFixed(0)}% · Load{" "}
                    {(latestFrame?.load1m ?? 0).toFixed(2)}
                  </span>
                </div>
              </div>
            </div>

            <div className="space-y-1.5 pt-2 border-t border-zinc-800">
              <div className="flex items-center justify-between">
                <span className="text-[11px] font-semibold text-zinc-400 uppercase tracking-wider">
                  快捷命令
                </span>
                <button
                  onClick={() => setAddingQuick((v) => !v)}
                  className="p-0.5 rounded hover:bg-zinc-800 text-zinc-400"
                  title="新增快捷命令"
                >
                  <Plus size={13} />
                </button>
              </div>
              {addingQuick && (
                <div className="p-2 rounded-lg bg-zinc-950 border border-zinc-800 space-y-1.5">
                  <input
                    value={newQcName}
                    onChange={(e) => setNewQcName(e.target.value)}
                    placeholder="名称"
                    className="w-full px-2 py-1 rounded bg-zinc-900 border border-zinc-700 text-[11px]"
                  />
                  <input
                    value={newQcCmd}
                    onChange={(e) => setNewQcCmd(e.target.value)}
                    placeholder="命令内容"
                    className="w-full px-2 py-1 rounded bg-zinc-900 border border-zinc-700 text-[11px] font-mono"
                  />
                  <button
                    onClick={() => void handleSaveQuickCommand()}
                    className="w-full py-1 rounded bg-sky-600 hover:bg-sky-500 text-white text-[11px]"
                  >
                    保存
                  </button>
                </div>
              )}
              <div className="space-y-1">
                {quickCommands.map((qc) => (
                  <div
                    key={qc.id}
                    className="w-full px-2 py-1.5 rounded-md bg-zinc-950/70 hover:bg-zinc-800 border border-zinc-800/70 group transition flex items-start gap-1"
                    title={qc.command}
                  >
                    <button
                      onClick={() =>
                        void invoke("ssh_input", {
                          sessionId: tab.id,
                          text: qc.autoEnter ? `${qc.command}\r` : qc.command,
                        }).catch((e) => onNotify?.(String(e)))
                      }
                      className="flex-1 min-w-0 text-left"
                    >
                      <div className="flex items-center justify-between gap-1">
                        <span className="text-zinc-200 truncate">{qc.name}</span>
                        <Play size={11} className="text-zinc-500 group-hover:text-sky-400 shrink-0" />
                      </div>
                      <div className="text-[10px] font-mono text-zinc-500 truncate">{qc.command}</div>
                    </button>
                    <button
                      onClick={() => void handleDeleteQuickCommand(qc.id)}
                      className="opacity-0 group-hover:opacity-100 p-0.5 rounded hover:bg-rose-600/80 text-zinc-500 hover:text-white shrink-0"
                      title="删除此快捷命令"
                    >
                      <Trash2 size={10} />
                    </button>
                  </div>
                ))}
              </div>
            </div>
          </aside>
        )}

        {/* 中栏（终端 + 底栏 SFTP） */}
        <div className="flex-1 min-w-0 flex flex-col overflow-hidden">
          <div className="flex-1 min-h-0 relative">
            <SshTerminalPane
              sessionId={tab.id}
              visible={visible}
              registerOutputHandler={registerOutputHandler}
            />
            {(tab.state === "Failed" || tab.state === "Disconnected") && (
              <div className="absolute inset-0 z-20 flex items-center justify-center bg-black/75 backdrop-blur-[2px] p-4">
                <div className="w-[450px] max-w-full rounded-2xl ku-fs-panel p-5 space-y-3.5 text-xs">
                  <div className="flex items-start gap-2.5">
                    <AlertTriangle size={18} className="text-amber-400 shrink-0 mt-0.5" />
                    <div className="min-w-0 space-y-1">
                      <div className="text-sm font-semibold">
                        {tab.title}（{tab.host}:{tab.port}）
                        {tab.state === "Failed" ? "SSH 连接失败" : "SSH 会话已断开"}
                      </div>
                      <div className="opacity-90 leading-relaxed">
                        {tab.state === "Failed"
                          ? "请确认目标主机 SSH 服务已启动，或重新输入正确的登录密码/私钥凭据。"
                          : "远端终端会话已关闭，可一键原地重连或更换凭据连接。"}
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
                      onClick={() => setSshCredOpen(true)}
                      className="px-3 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white font-medium flex items-center gap-1.5"
                    >
                      <KeyRound size={13} /> 输入凭据连接
                    </button>
                    {onReconnect && (
                      <button
                        onClick={onReconnect}
                        className="px-3 py-1.5 rounded-lg ku-fs-btn flex items-center gap-1.5"
                      >
                        <RefreshCw size={13} /> 立即重连
                      </button>
                    )}
                  </div>
                </div>
              </div>
            )}
          </div>

          {/* 底栏：双栏 SFTP 文件浏览器 */}
          {showBottom && (
            <div className="h-52 shrink-0 border-t border-zinc-800 bg-zinc-900/90 flex flex-col text-xs">
              {transfers.filter((t) => !t.done).length > 0 && (
                <div className="px-3 py-1 bg-sky-950/60 border-b border-sky-800/50 flex items-center gap-3 text-[11px]">
                  {transfers
                    .filter((t) => !t.done)
                    .map((t) => {
                      const pct =
                        t.totalBytes > 0
                          ? Math.round((t.transferredBytes / t.totalBytes) * 100)
                          : 0;
                      return (
                        <div key={t.transferId} className="flex items-center gap-2">
                          <span>
                            {t.direction === "upload" ? "上传" : "下载"} {pct}% (
                            {fmtBytes(t.transferredBytes)}/{fmtBytes(t.totalBytes)})
                          </span>
                          <button
                            onClick={() =>
                              void invoke("sftp_cancel_transfer", { transferId: t.transferId }).catch(() => {})
                            }
                            className="text-rose-400 hover:underline"
                          >
                            取消
                          </button>
                        </div>
                      );
                    })}
                </div>
              )}

              <div className="flex-1 min-h-0 grid grid-cols-2 divide-x divide-zinc-800">
                {/* 左侧本地文件 */}
                <div className="flex flex-col min-h-0">
                  <div className="flex items-center gap-1.5 px-2 py-1 bg-zinc-950/60 border-b border-zinc-800">
                    <span className="text-[11px] font-medium text-zinc-400 shrink-0">本地</span>
                    <button
                      onClick={() => void refreshLocal("__DRIVES__")}
                      className="px-1.5 py-0.5 rounded bg-zinc-900 hover:bg-zinc-800 border border-zinc-800 text-[10px] text-zinc-300 shrink-0"
                      title="列出本机所有磁盘盘符"
                    >
                      盘符
                    </button>
                    <input
                      value={localDir.cwd === "__DRIVES__" ? "此电脑 (全部盘符)" : localDir.cwd}
                      onChange={(e) => setLocalDir((d) => ({ ...d, cwd: e.target.value }))}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") void refreshLocal(localDir.cwd);
                      }}
                      className="flex-1 min-w-0 bg-zinc-900 border border-zinc-800 rounded px-1.5 py-0.5 text-[11px] font-mono text-zinc-300"
                    />
                    <button
                      onClick={() => {
                        const trimmed = localDir.cwd.trim();
                        if (!trimmed || trimmed === "__DRIVES__") return;
                        if (/^[A-Za-z]:\\?$/.test(trimmed)) {
                          void refreshLocal("__DRIVES__");
                          return;
                        }
                        const cleaned = trimmed.replace(/[\\/]+$/, "");
                        const idx = Math.max(cleaned.lastIndexOf("\\"), cleaned.lastIndexOf("/"));
                        if (idx <= 2 && /^[A-Za-z]:/.test(cleaned)) {
                          void refreshLocal(`${cleaned.slice(0, 2)}\\`);
                        } else if (idx > 0) {
                          void refreshLocal(cleaned.slice(0, idx));
                        } else {
                          void refreshLocal("__DRIVES__");
                        }
                      }}
                      className="px-1.5 py-0.5 rounded hover:bg-zinc-800 text-zinc-400"
                      title="上级目录"
                    >
                      ..
                    </button>
                    <button
                      onClick={() => void refreshLocal(localDir.cwd)}
                      className="p-1 rounded hover:bg-zinc-800 text-zinc-400"
                      title="刷新本地目录"
                    >
                      <RefreshCw size={11} />
                    </button>
                  </div>
                  <div className="flex-1 overflow-y-auto divide-y divide-zinc-800/40">
                    {localDir.entries.map((entry) => (
                      <div
                        key={entry.path}
                        className="flex items-center justify-between px-2 py-1 hover:bg-zinc-800/50 group"
                      >
                        <button
                          onClick={() => entry.isDir && void refreshLocal(entry.path)}
                          className="flex items-center gap-1.5 min-w-0 text-left flex-1"
                        >
                          <Folder
                            size={12}
                            className={entry.isDir ? "text-amber-400 shrink-0" : "text-zinc-500 shrink-0"}
                          />
                          <span className="truncate text-[11px]">{entry.name}</span>
                        </button>
                        <div className="flex items-center gap-2 shrink-0">
                          <span className="text-[10px] font-mono text-zinc-500">
                            {entry.isDir ? "" : fmtBytes(entry.size)}
                          </span>
                          {!entry.isDir && (
                            <button
                              onClick={() => void handleUploadFromLocal(entry.path, entry.name)}
                              className="opacity-0 group-hover:opacity-100 p-0.5 rounded bg-sky-600/80 hover:bg-sky-500 text-white"
                              title="上传到右侧远端目录"
                            >
                              <Upload size={11} />
                            </button>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                </div>

                {/* 右侧远端 SFTP 文件 */}
                <div className="flex flex-col min-h-0">
                  <div className="flex items-center gap-1.5 px-2 py-1 bg-zinc-950/60 border-b border-zinc-800">
                    <span className="text-[11px] font-medium text-emerald-400 shrink-0">远端</span>
                    <input
                      value={remoteDir.cwd}
                      onChange={(e) => setRemoteDir((d) => ({ ...d, cwd: e.target.value }))}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") void refreshRemote(remoteDir.cwd);
                      }}
                      className="flex-1 min-w-0 bg-zinc-900 border border-zinc-800 rounded px-1.5 py-0.5 text-[11px] font-mono text-zinc-300"
                    />
                    <button
                      onClick={() => {
                        const parent =
                          remoteDir.cwd.replace(/\/+$/, "").replace(/\/[^/]+$/, "") || "/";
                        void refreshRemote(parent);
                      }}
                      className="px-1.5 py-0.5 rounded hover:bg-zinc-800 text-zinc-400"
                      title="上级目录"
                    >
                      ..
                    </button>
                    <button
                      onClick={async () => {
                        const name = window.prompt("新建远端目录名：");
                        if (!name?.trim()) return;
                        const p = `${remoteDir.cwd.replace(/\/+$/, "")}/${name.trim()}`;
                        try {
                          await invoke("sftp_mkdir", { sessionId: tab.id, path: p });
                          void refreshRemote(remoteDir.cwd);
                        } catch (e) {
                          onNotify?.(`创建目录失败：${String(e)}`);
                        }
                      }}
                      className="p-1 rounded hover:bg-zinc-800 text-zinc-400"
                      title="新建目录"
                    >
                      <FolderPlus size={11} />
                    </button>
                    {isWebBrowserMode() && (
                      <>
                        <input
                          ref={webUploadInputRef}
                          type="file"
                          multiple
                          className="hidden"
                          onChange={(e) => void handleWebUploadFiles(e.target.files)}
                        />
                        <button
                          disabled={webUploading}
                          onClick={() => webUploadInputRef.current?.click()}
                          className="px-1.5 py-0.5 rounded bg-sky-600/80 hover:bg-sky-500 disabled:opacity-50 text-white flex items-center gap-1 shrink-0"
                          title="从浏览器选择本机文件上传到当前远端目录"
                        >
                          <Upload size={11} />
                          <span className="text-[10px]">{webUploading ? "上传中..." : "上传"}</span>
                        </button>
                      </>
                    )}
                    <button
                      onClick={() => void refreshRemote(remoteDir.cwd)}
                      className="p-1 rounded hover:bg-zinc-800 text-zinc-400"
                      title="刷新远端目录"
                    >
                      <RefreshCw size={11} className={sftpLoading ? "animate-spin" : ""} />
                    </button>
                  </div>
                  {sftpErr && (
                    <div className="px-2 py-1 text-[11px] text-rose-400 bg-rose-950/40">{sftpErr}</div>
                  )}
                  <div className="flex-1 overflow-y-auto divide-y divide-zinc-800/40">
                    {remoteDir.entries.map((entry) => (
                      <div
                        key={entry.path}
                        className="flex items-center justify-between px-2 py-1 hover:bg-zinc-800/50 group"
                      >
                        <button
                          onClick={() => entry.isDir && void refreshRemote(entry.path)}
                          className="flex items-center gap-1.5 min-w-0 text-left flex-1"
                        >
                          <Folder
                            size={12}
                            className={entry.isDir ? "text-sky-400 shrink-0" : "text-zinc-500 shrink-0"}
                          />
                          <span className="truncate text-[11px]">{entry.name}</span>
                        </button>
                        <div className="flex items-center gap-1 shrink-0">
                          <span className="text-[10px] font-mono text-zinc-500">
                            {entry.permissionsText} {entry.isDir ? "" : fmtBytes(entry.size)}
                          </span>
                          {!entry.isDir && (
                            <>
                              <button
                                onClick={() => {
                                  setShowRight(true);
                                  void sendAiPrompt(`请读取并审计配置文件 ${entry.path}，指出潜在风险与优化建议。`);
                                }}
                                className="opacity-0 group-hover:opacity-100 p-0.5 rounded bg-violet-600/80 hover:bg-violet-500 text-white"
                                title="交给 AI 审计此配置文件"
                              >
                                <FileCode2 size={11} />
                              </button>
                              <button
                                onClick={() => void handleDownloadToLocal(entry.path, entry.name)}
                                className="opacity-0 group-hover:opacity-100 p-0.5 rounded bg-emerald-600/80 hover:bg-emerald-500 text-white"
                                title={
                                  isWebBrowserMode()
                                    ? "通过浏览器直接下载到本地"
                                    : "下载到左侧本地目录"
                                }
                              >
                                <Download size={11} />
                              </button>
                            </>
                          )}
                          <button
                            onClick={async () => {
                              const nextName = window.prompt(`重命名 ${entry.name} 为：`, entry.name);
                              if (!nextName?.trim() || nextName.trim() === entry.name) return;
                              const baseDir = remoteDir.cwd.replace(/\/+$/, "");
                              const newPath = `${baseDir}/${nextName.trim()}`;
                              try {
                                await invoke("sftp_rename", {
                                  sessionId: tab.id,
                                  oldPath: entry.path,
                                  newPath,
                                });
                                onNotify?.(`已重命名为 ${nextName.trim()}`);
                                void refreshRemote(remoteDir.cwd);
                              } catch (e) {
                                onNotify?.(`重命名失败：${String(e)}`);
                              }
                            }}
                            className="opacity-0 group-hover:opacity-100 p-0.5 rounded hover:bg-zinc-700 text-zinc-400 hover:text-sky-300"
                            title="重命名"
                          >
                            <Pencil size={11} />
                          </button>
                          <button
                            onClick={async () => {
                              const raw = window.prompt(
                                `修改 ${entry.name} 权限（八进制，如 755 或 644）：`,
                                entry.isDir ? "755" : "644"
                              );
                              if (!raw?.trim()) return;
                              if (!/^[0-7]{3,4}$/.test(raw.trim())) {
                                onNotify?.("权限格式无效，请输入 3~4 位八进制数字（如 644 / 755）");
                                return;
                              }
                              try {
                                await invoke("sftp_chmod", {
                                  sessionId: tab.id,
                                  path: entry.path,
                                  mode: parseInt(raw.trim(), 8),
                                });
                                onNotify?.(`已修改权限为 ${raw.trim()}`);
                                void refreshRemote(remoteDir.cwd);
                              } catch (e) {
                                onNotify?.(`修改权限失败：${String(e)}`);
                              }
                            }}
                            className="opacity-0 group-hover:opacity-100 p-0.5 rounded hover:bg-zinc-700 text-zinc-400 hover:text-amber-300"
                            title="修改权限 (chmod)"
                          >
                            <Shield size={11} />
                          </button>
                          <button
                            onClick={async () => {
                              if (!window.confirm(`确认删除远端 ${entry.path}？`)) return;
                              try {
                                await invoke("sftp_remove", {
                                  sessionId: tab.id,
                                  path: entry.path,
                                  isDir: entry.isDir,
                                });
                                void refreshRemote(remoteDir.cwd);
                              } catch (e) {
                                onNotify?.(`删除失败：${String(e)}`);
                              }
                            }}
                            className="opacity-0 group-hover:opacity-100 p-0.5 rounded hover:bg-rose-600/80 text-zinc-400 hover:text-white"
                            title="删除"
                          >
                            <Trash2 size={11} />
                          </button>
                        </div>
                      </div>
                    ))}
                  </div>
                </div>
              </div>
            </div>
          )}
        </div>

        {/* 右栏：ZCode 风格 Pi AI 运维面板（红线 #26：强制 min-w-0 break-words 防溢出） */}
        {showRight && (
          <aside className="w-96 shrink-0 border-l border-zinc-800 bg-zinc-900/80 flex flex-col min-w-0">
            <div className="px-3 py-2 border-b border-zinc-800 flex items-center justify-between gap-2 text-xs">
              <div className="flex items-center gap-1.5 font-medium text-violet-300">
                <Bot size={15} />
                <span>Pi AI 运维助手</span>
              </div>
              <div className="flex items-center gap-1">
                <select
                  value={safetyMode}
                  onChange={(e) => {
                    const next = e.target.value as SafetyMode;
                    setSafetyMode(next);
                    void invoke("ai_set_safety_mode", { sessionId: tab.id, mode: next }).catch(
                      () => {}
                    );
                  }}
                  className="rounded bg-zinc-950 border border-zinc-700 px-1.5 py-0.5 text-[11px] text-zinc-200"
                  title="安全模式"
                >
                  <option value="readonly">只读模式</option>
                  <option value="copilot">协同审批</option>
                  <option value="autonomous">自动运维</option>
                </select>
                <button
                  onClick={async () => {
                    try {
                      const savePath = await invoke<string | null>("pick_save_file", {
                        title: "导出 AI 运维诊断报告",
                        defaultName: `${tab.title}-ops-report.md`,
                        extensions: ["md"],
                      });
                      if (!savePath) return;
                      await invoke("ai_export_markdown", { sessionId: tab.id, savePath });
                      onNotify?.(`诊断报告已导出：${savePath}`);
                    } catch (e) {
                      onNotify?.(`导出报告失败：${String(e)}`);
                    }
                  }}
                  className="px-1.5 py-0.5 rounded hover:bg-zinc-800 text-zinc-400 text-[11px]"
                  title="导出脱敏 Markdown 报告"
                >
                  导出
                </button>
                <button
                  onClick={() => {
                    void invoke("ai_clear_session", { sessionId: tab.id }).catch(() => {});
                    setAiMessages([]);
                    setRollbacks([]);
                    setApprovalQueue([]);
                    setAiRunning(false);
                    setTokenUsage((prev) => ({ used: 0, limit: prev.limit }));
                  }}
                  className="px-1.5 py-0.5 rounded hover:bg-zinc-800 text-zinc-400 text-[11px]"
                >
                  清空
                </button>
              </div>
            </div>

            {/* 上下文窗口用量条 */}
            <div className="px-3 py-1 bg-zinc-950/60 border-b border-zinc-800/70 flex items-center gap-2 text-[10px] text-zinc-400">
              <span>上下文 {usagePct}%</span>
              <div className="flex-1 h-1.5 rounded-full bg-zinc-800 overflow-hidden">
                <div
                  className={`h-full transition-all ${
                    usagePct >= 75 ? "bg-amber-400" : "bg-violet-500"
                  }`}
                  style={{ width: `${usagePct}%` }}
                />
              </div>
              <span className="font-mono">
                {Math.round(tokenUsage.used / 1000)}k/{Math.round(tokenUsage.limit / 1000)}k
              </span>
            </div>

            {/* 对话消息流 */}
            <div ref={aiScrollRef} className="flex-1 overflow-y-auto p-3 space-y-3 text-xs min-w-0">
              {aiMessages.length === 0 && (
                <div className="rounded-xl border border-zinc-800 bg-zinc-950/60 p-3 space-y-2 text-zinc-400">
                  <div className="font-medium text-zinc-200">直接向 AI 描述运维故障：</div>
                  <div className="flex flex-wrap gap-1.5">
                    {[
                      "排查当前 CPU / 内存占用最高的进程",
                      "检查 Nginx 配置与最近 50 条错误日志",
                      "查看系统磁盘空间与大文件分布",
                    ].map((s) => (
                      <button
                        key={s}
                        onClick={() => void sendAiPrompt(s)}
                        className="text-left px-2 py-1 rounded-lg bg-zinc-900 hover:bg-zinc-800 border border-zinc-800 text-[11px] text-zinc-300"
                      >
                        {s}
                      </button>
                    ))}
                  </div>
                </div>
              )}

              {aiMessages.map((msg) => (
                <div
                  key={msg.id}
                  className={`min-w-0 break-words rounded-xl p-2.5 ${
                    msg.role === "user"
                      ? "bg-sky-600/20 border border-sky-500/30 text-zinc-100 ml-6"
                      : "bg-zinc-950/80 border border-zinc-800 text-zinc-200"
                  }`}
                >
                  {msg.reasoning && (
                    <details className="mb-2 text-[11px] text-zinc-400 bg-zinc-900/80 rounded-lg px-2 py-1">
                      <summary className="cursor-pointer select-none font-medium text-zinc-400">
                        思考过程 ({msg.reasoning.length} 字)
                      </summary>
                      <pre className="mt-1 whitespace-pre-wrap break-words font-mono text-[10px] text-zinc-400">
                        {msg.reasoning}
                      </pre>
                    </details>
                  )}

                  {msg.tools && msg.tools.length > 0 && (
                    <div className="mb-2 space-y-1.5">
                      {msg.tools.map((t) => {
                        const open = !!expandedTools[t.callId];
                        return (
                          <div
                            key={t.callId}
                            className="rounded-lg border border-zinc-800 bg-zinc-900/90 overflow-hidden"
                          >
                            <button
                              onClick={() =>
                                setExpandedTools((m) => ({ ...m, [t.callId]: !m[t.callId] }))
                              }
                              className="w-full px-2 py-1 flex items-center justify-between text-[11px] hover:bg-zinc-800/60"
                            >
                              <span className="flex items-center gap-1.5 font-mono truncate">
                                {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                                <span className="text-violet-300">{t.toolName}</span>
                              </span>
                              <span
                                className={`text-[10px] px-1.5 py-0.5 rounded ${
                                  !t.done
                                    ? "bg-amber-500/20 text-amber-300"
                                    : t.success
                                    ? "bg-emerald-500/20 text-emerald-300"
                                    : "bg-rose-500/20 text-rose-300"
                                }`}
                              >
                                {!t.done ? "执行中" : t.success ? "完成" : "已拦截/失败"}
                              </span>
                            </button>
                            {open && (
                              <div className="px-2 py-1.5 border-t border-zinc-800 space-y-1.5 text-[10px] font-mono">
                                <div className="text-zinc-400 break-all">参数: {t.arguments}</div>
                                {t.unifiedDiff && (
                                  <pre className="p-1.5 rounded bg-zinc-950 overflow-x-auto text-[10px] leading-relaxed">
                                    {t.unifiedDiff}
                                  </pre>
                                )}
                                {t.outputPreview && (
                                  <pre className="p-1.5 rounded bg-zinc-950 overflow-x-auto max-h-40 text-zinc-300 whitespace-pre-wrap break-words">
                                    {t.outputPreview}
                                  </pre>
                                )}
                                {t.rollbackId && (() => {
                                  const rbRecord = rollbacks.find((r) => r.id === t.rollbackId);
                                  const alreadyRolledBack = Boolean(rbRecord?.rolledBack);
                                  return (
                                    <button
                                      disabled={alreadyRolledBack}
                                      onClick={async () => {
                                        try {
                                          const msgText = await invoke<string>("ai_rollback", {
                                            sessionId: tab.id,
                                            rollbackId: t.rollbackId,
                                          });
                                          onNotify?.(msgText);
                                          void invoke<[unknown, FileRollbackRecord[], SafetyMode]>(
                                            "ai_get_snapshot",
                                            { sessionId: tab.id }
                                          )
                                            .then(([, rbs]) => setRollbacks(rbs))
                                            .catch(() => {});
                                        } catch (e) {
                                          onNotify?.(String(e));
                                        }
                                      }}
                                      className={`px-2 py-1 rounded flex items-center gap-1 ${
                                        alreadyRolledBack
                                          ? "bg-zinc-800 text-zinc-500 cursor-not-allowed"
                                          : "bg-amber-600/80 hover:bg-amber-500 text-white"
                                      }`}
                                    >
                                      <RotateCcw size={11} />{" "}
                                      {alreadyRolledBack ? "已回滚" : "一键回滚此文件改动"}
                                    </button>
                                  );
                                })()}
                              </div>
                            )}
                          </div>
                        );
                      })}
                    </div>
                  )}

                  <div className="whitespace-pre-wrap break-words leading-relaxed min-w-0">
                    {msg.content || (aiRunning && msg.role === "assistant" ? "正在分析..." : "")}
                  </div>
                </div>
              ))}

              {/* Diff / 高危命令审批卡（FIFO 队列，支持并发审批逐条确认不丢单） */}
              {pendingApproval && (
                <div className="rounded-xl border border-amber-500/60 bg-amber-950/40 p-3 space-y-2">
                  <div className="flex items-center justify-between gap-1.5 text-amber-300 font-semibold">
                    <span className="flex items-center gap-1.5">
                      <ShieldAlert size={14} />
                      <span>{pendingApproval.summary}</span>
                    </span>
                    {approvalQueue.length > 1 && (
                      <span className="text-[10px] font-mono px-1.5 py-0.5 rounded bg-amber-500/20">
                        1/{approvalQueue.length}
                      </span>
                    )}
                  </div>
                  <div className="font-mono text-[11px] text-zinc-200 break-all bg-zinc-950/80 px-2 py-1 rounded">
                    {pendingApproval.commandOrPath}
                  </div>
                  {pendingApproval.dangerWarning && (
                    <div className="text-[11px] text-rose-300 bg-rose-950/60 border border-rose-500/40 rounded px-2 py-1">
                      {pendingApproval.dangerWarning}
                    </div>
                  )}
                  {pendingApproval.unifiedDiff && (
                    <pre className="p-2 rounded bg-zinc-950 border border-zinc-800 overflow-x-auto max-h-48 text-[10px] font-mono leading-relaxed">
                      {pendingApproval.unifiedDiff.split("\n").map((line, i) => (
                        <div
                          key={i}
                          className={
                            line.startsWith("+") && !line.startsWith("+++")
                              ? "text-emerald-400 bg-emerald-950/40"
                              : line.startsWith("-") && !line.startsWith("---")
                              ? "text-rose-400 bg-rose-950/40"
                              : "text-zinc-400"
                          }
                        >
                          {line}
                        </div>
                      ))}
                    </pre>
                  )}
                  <div className="flex items-center gap-2 pt-1">
                    <button
                      onClick={() => {
                        const cur = pendingApproval;
                        setApprovalQueue((prev) => prev.slice(1));
                        void invoke("ai_resolve_approval", {
                          sessionId: tab.id,
                          approvalId: cur.approvalId,
                          approved: true,
                        }).catch(() => {});
                      }}
                      className="flex-1 py-1.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white font-medium flex items-center justify-center gap-1"
                    >
                      <Check size={13} /> 批准执行
                    </button>
                    <button
                      onClick={() => {
                        const cur = pendingApproval;
                        setApprovalQueue((prev) => prev.slice(1));
                        void invoke("ai_resolve_approval", {
                          sessionId: tab.id,
                          approvalId: cur.approvalId,
                          approved: false,
                        }).catch(() => {});
                      }}
                      className="flex-1 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 text-zinc-200 flex items-center justify-center gap-1"
                    >
                      <X size={13} /> 拒绝
                    </button>
                  </div>
                </div>
              )}

              {rollbacks.filter((r) => r.previousContent != null).length > 0 && (
                <details className="rounded-xl border border-zinc-800 bg-zinc-950/70 px-2.5 py-2 text-[11px]">
                  <summary className="cursor-pointer select-none text-zinc-300 font-medium">
                    本次会话配置文件回滚点（
                    {rollbacks.filter((r) => !r.rolledBack && r.previousContent != null).length}{" "}
                    个可回滚）
                  </summary>
                  <div className="mt-2 space-y-1.5">
                    {rollbacks
                      .filter((r) => r.previousContent != null)
                      .map((rb) => (
                        <div
                          key={rb.id}
                          className="flex items-center justify-between gap-2 px-2 py-1 rounded bg-zinc-900 border border-zinc-800"
                        >
                          <div className="min-w-0 font-mono text-[10px]">
                            <div className="text-zinc-200 truncate" title={rb.path}>
                              {rb.path}
                            </div>
                            <div className="text-zinc-500">
                              {rb.appliedAt.slice(11, 19)}
                            </div>
                          </div>
                          <button
                            disabled={rb.rolledBack}
                            onClick={async () => {
                              try {
                                const msgText = await invoke<string>("ai_rollback", {
                                  sessionId: tab.id,
                                  rollbackId: rb.id,
                                });
                                onNotify?.(msgText);
                                void invoke<[unknown, FileRollbackRecord[], SafetyMode]>(
                                  "ai_get_snapshot",
                                  { sessionId: tab.id }
                                )
                                  .then(([, rbs]) => setRollbacks(rbs))
                                  .catch(() => {});
                              } catch (e) {
                                onNotify?.(String(e));
                              }
                            }}
                            className={`px-2 py-0.5 rounded text-[10px] shrink-0 flex items-center gap-1 ${
                              rb.rolledBack
                                ? "bg-zinc-800 text-zinc-500 cursor-not-allowed"
                                : "bg-amber-600/80 hover:bg-amber-500 text-white"
                            }`}
                          >
                            <RotateCcw size={10} /> {rb.rolledBack ? "已回滚" : "回滚"}
                          </button>
                        </div>
                      ))}
                  </div>
                </details>
              )}
            </div>

            {/* ZCode 圆角输入卡（支持运行中 Steer 插话与一键 Abort） */}
            <div className="p-2.5 border-t border-zinc-800">
              <div className="rounded-xl border border-zinc-700 bg-zinc-950 p-2 flex flex-col gap-1.5 focus-within:border-violet-500">
                <textarea
                  rows={2}
                  value={aiInput}
                  onChange={(e) => setAiInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (
                      e.key === "Enter" &&
                      !e.shiftKey &&
                      !e.nativeEvent.isComposing &&
                      e.keyCode !== 229
                    ) {
                      e.preventDefault();
                      void sendAiPrompt();
                    }
                  }}
                  placeholder={
                    aiRunning
                      ? "AI 运行中：输入补充指令可实时插话 (Steer)..."
                      : "输入运维问题，Enter 发送 / Shift+Enter 换行..."
                  }
                  className="w-full resize-none bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-500"
                />
                <div className="flex items-center justify-between">
                  <span className="text-[10px] text-zinc-500">
                    写前 SHA-256 漂移校验 · 双向脱敏
                  </span>
                  <div className="flex items-center gap-1.5">
                    {aiRunning && (
                      <button
                        onClick={() => void invoke("ai_abort", { sessionId: tab.id }).catch(() => {})}
                        className="px-2 py-1 rounded-lg bg-rose-600 hover:bg-rose-500 text-white text-[11px] flex items-center gap-1"
                      >
                        <Square size={11} /> 中止
                      </button>
                    )}
                    <button
                      onClick={() => void sendAiPrompt()}
                      className="px-2.5 py-1 rounded-lg bg-violet-600 hover:bg-violet-500 text-white text-[11px] flex items-center gap-1"
                    >
                      <Send size={11} /> {aiRunning ? "插话" : "发送"}
                    </button>
                  </div>
                </div>
              </div>
            </div>
          </aside>
        )}
      </div>

      {sshCredOpen && (
        <SshAuthPromptModal
          prompt={{
            sessionId: tab.id,
            serverId: tab.serverId,
            title: tab.title,
            host: tab.host,
            port: tab.port,
            username: tab.title.includes("@") ? tab.title.split("@")[0] : "root",
          }}
          onSubmit={({ username, password, privateKeyPath, passphrase, saveToServer }) => {
            setSshCredOpen(false);
            void invoke("ssh_reconnect_with_credentials", {
              sessionId: tab.id,
              username,
              password,
              privateKeyPath,
              passphrase,
              saveForServerId: saveToServer ? tab.serverId ?? null : null,
            })
              .then(() =>
                onNotify?.(
                  saveToServer
                    ? "SSH 凭据已加密保存，正在重新连接..."
                    : "正在使用输入的凭据重新连接 SSH..."
                )
              )
              .catch((err) => onNotify?.(`SSH 凭据重连失败：${String(err)}`));
          }}
          onCancel={() => setSshCredOpen(false)}
        />
      )}
    </div>
  );
};
