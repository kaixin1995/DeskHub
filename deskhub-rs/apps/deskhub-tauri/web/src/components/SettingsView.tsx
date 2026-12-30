import React, { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  Bot,
  Copy,
  Database,
  Download,
  ExternalLink,
  FolderOpen,
  Globe,
  KeyRound,
  LogOut,
  Play,
  Plus,
  RefreshCw,
  ScrollText,
  Shield,
  ShieldAlert,
  Sliders,
  Square,
  Trash2,
  Upload,
} from "lucide-react";
import { ImportPreviewModal, type ImportPreviewData } from "./Modals";
import { isWebBrowserMode } from "../web/webBridge";
import type {
  AiSettings,
  AuditEventRecord,
  CatalogSnapshot,
  RuntimeInfo,
  WebServerStatus,
} from "../types";

interface CustomDangerRule {
  id: string;
  name: string;
  pattern: string;
  description: string;
  critical: boolean;
  enabled: boolean;
}

interface Props {
  runtimeInfo: RuntimeInfo | null;
  catalog: CatalogSnapshot | null;
  appSettings: Record<string, string>;
  onSettingChanged: (key: string, value: string) => Promise<void>;
  onRefreshAll: () => Promise<void>;
  onNotify: (msg: string) => void;
}

export const SettingsView: React.FC<Props> = ({
  runtimeInfo,
  catalog,
  appSettings,
  onSettingChanged,
  onRefreshAll,
  onNotify,
}) => {
  const [tab, setTab] = useState<
    "general" | "web" | "vault" | "ai" | "danger" | "data" | "hosts" | "audit"
  >("general");

  // Web 工作台服务状态与表单草稿
  const [webStatus, setWebStatus] = useState<WebServerStatus | null>(null);
  const [webBusy, setWebBusy] = useState(false);
  const [webBindHost, setWebBindHost] = useState("0.0.0.0");
  const [webPortDraft, setWebPortDraft] = useState("17888");
  const [webAutoStart, setWebAutoStart] = useState(false);
  const [webTlsCert, setWebTlsCert] = useState("");
  const [webTlsKey, setWebTlsKey] = useState("");
  const [webPwdNew, setWebPwdNew] = useState("");
  const [webPwdConfirm, setWebPwdConfirm] = useState("");
  const [webKickOnPwdChange, setWebKickOnPwdChange] = useState(true);

  const syncWebDrafts = (st: WebServerStatus) => {
    setWebStatus(st);
    setWebBindHost(st.bindHost || "0.0.0.0");
    setWebPortDraft(String(st.port || 17888));
    setWebAutoStart(Boolean(st.autoStart));
    setWebTlsCert(st.tlsCertPath ?? "");
    setWebTlsKey(st.tlsKeyPath ?? "");
  };

  const refreshWebStatus = async (syncDraft = false) => {
    try {
      const st = await invoke<WebServerStatus>("web_server_status");
      if (syncDraft) syncWebDrafts(st);
      else setWebStatus(st);
    } catch {
      // ignore
    }
  };

  // Vault state
  const [masterPwd, setMasterPwd] = useState("");
  const [oldMasterPwd, setOldMasterPwd] = useState("");
  const [recoveryKeyShown, setRecoveryKeyShown] = useState<string | null>(null);

  // AI settings
  const [ai, setAi] = useState<AiSettings>({
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "",
    model: "deepseek-chat",
    reasoning: "",
    contextWindowTokens: 128000,
  });
  const [aiCtxDraft, setAiCtxDraft] = useState("128000");
  const [models, setModels] = useState<string[]>([]);
  const [aiBusy, setAiBusy] = useState(false);

  // Migration package password prompt modal (replaces plaintext window.prompt)
  const [migrationPromptPath, setMigrationPromptPath] = useState<string | null>(null);
  const [migrationPromptPwd, setMigrationPromptPwd] = useState("");
  const [migrationImporting, setMigrationImporting] = useState(false);

  // Danger rules
  const [builtinRules, setBuiltinRules] = useState<CustomDangerRule[]>([]);
  const [newRuleName, setNewRuleName] = useState("");
  const [newRulePattern, setNewRulePattern] = useState("");
  const [newRuleDesc, setNewRuleDesc] = useState("");
  const [newRuleCritical, setNewRuleCritical] = useState(true);

  // Import preview modal
  const [importPreview, setImportPreview] = useState<ImportPreviewData | null>(null);

  // Audit
  const [audits, setAudits] = useState<AuditEventRecord[]>([]);

  // 本地输入草稿态（失焦或回车落盘，避免每次按键刷 SQLite）
  const [reconnectDelaysDraft, setReconnectDelaysDraft] = useState(
    appSettings["ui.autoReconnect.delays"] ?? "5000,15000,60000"
  );
  const [reconnectMaxDraft, setReconnectMaxDraft] = useState(
    appSettings["ui.autoReconnect.max"] ?? "3"
  );
  const [batchConcDraft, setBatchConcDraft] = useState(
    appSettings["ui.batchConnectConcurrency"] ?? "5"
  );

  useEffect(() => {
    setReconnectDelaysDraft(appSettings["ui.autoReconnect.delays"] ?? "5000,15000,60000");
    setReconnectMaxDraft(appSettings["ui.autoReconnect.max"] ?? "3");
    setBatchConcDraft(appSettings["ui.batchConnectConcurrency"] ?? "5");
  }, [
    appSettings["ui.autoReconnect.delays"],
    appSettings["ui.autoReconnect.max"],
    appSettings["ui.batchConnectConcurrency"],
  ]);

  const customDangerRules = useMemo<CustomDangerRule[]>(() => {
    const raw = appSettings["ssh.dangerRules"];
    if (!raw) return [];
    try {
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? parsed : [];
    } catch {
      return [];
    }
  }, [appSettings]);

  const saveCustomDangerRules = async (next: CustomDangerRule[]) => {
    await onSettingChanged("ssh.dangerRules", JSON.stringify(next));
  };

  useEffect(() => {
    void invoke<AiSettings | null>("get_ai_settings")
      .then((loaded) => {
        if (loaded) {
          setAi(loaded);
          setAiCtxDraft(String(loaded.contextWindowTokens || 128000));
        }
      })
      .catch(() => {});
    void refreshWebStatus(true);
  }, []);

  useEffect(() => {
    if (tab === "audit") {
      void invoke<AuditEventRecord[]>("list_audit_events", { limit: 100 })
        .then(setAudits)
        .catch(() => {});
    } else if (tab === "danger" && builtinRules.length === 0) {
      void invoke<CustomDangerRule[]>("list_builtin_danger_rules")
        .then(setBuiltinRules)
        .catch(() => {});
    } else if (tab === "web") {
      void refreshWebStatus(true);
    }
  }, [tab, builtinRules.length]);

  const isTruthy = (val: string | undefined, fallback: boolean) => {
    if (val === undefined) return fallback;
    const low = val.trim().toLowerCase();
    return low !== "0" && low !== "false";
  };

  return (
    <div className="w-full h-full flex bg-zinc-950 text-zinc-200 overflow-hidden text-xs">
      <nav className="w-48 shrink-0 border-r border-zinc-800 bg-zinc-900/60 p-3 space-y-1">
        <div className="px-2 pb-2 text-sm font-semibold text-zinc-100">系统设置</div>
        {[
          { id: "general", icon: Sliders, label: "常规与连接策略" },
          { id: "web", icon: Globe, label: "Web 远程工作台" },
          { id: "vault", icon: Shield, label: "凭据库与主密码" },
          { id: "ai", icon: Bot, label: "AI 运维服务商" },
          { id: "danger", icon: ShieldAlert, label: "高危命令防护" },
          { id: "data", icon: Database, label: "导入导出与迁移包" },
          { id: "hosts", icon: KeyRound, label: "已知主机指纹" },
          { id: "audit", icon: ScrollText, label: "安全审计日志" },
        ].map((item) => {
          const Icon = item.icon;
          return (
            <button
              key={item.id}
              onClick={() => setTab(item.id as typeof tab)}
              className={`w-full px-2.5 py-2 rounded-lg flex items-center gap-2 transition ${
                tab === item.id
                  ? "bg-sky-600/20 text-sky-300 font-medium"
                  : "text-zinc-400 hover:bg-zinc-800"
              }`}
            >
              <Icon size={14} /> {item.label}
              {item.id === "web" && webStatus?.running && (
                <span className="ml-auto w-2 h-2 rounded-full bg-emerald-400" title="Web 服务运行中" />
              )}
            </button>
          );
        })}
      </nav>

      <div className="flex-1 overflow-y-auto p-6 max-w-3xl space-y-5">
        {tab === "web" && (
          <>
            <div className="flex items-center justify-between gap-3">
              <div>
                <h2 className="text-base font-semibold flex items-center gap-2">
                  Web 远程工作台
                  <span
                    className={`px-2 py-0.5 rounded-full text-[10px] font-medium border ${
                      webStatus?.running
                        ? "bg-emerald-950/60 text-emerald-300 border-emerald-700/60"
                        : "bg-zinc-900 text-zinc-400 border-zinc-700"
                    }`}
                  >
                    {webStatus?.running ? "运行中" : "已停止"}
                  </span>
                  {webStatus?.running && (
                    <span className="px-2 py-0.5 rounded-full text-[10px] font-mono bg-sky-950/60 text-sky-300 border border-sky-700/50">
                      {webStatus.tlsEnabled ? "HTTPS" : "HTTP"} · {webStatus.activeSessions} 个在线浏览器会话
                    </span>
                  )}
                </h2>
                <div className="text-zinc-500 mt-0.5">
                  开启后可在局域网或公网（配反向代理/HTTPS）直接使用 Chrome / Edge / Safari 远控 RDP、SSH/SFTP、KuKu 与 Pi AI 运维。
                </div>
              </div>
              <button
                onClick={() => void refreshWebStatus(true)}
                className="px-2.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 text-zinc-200 flex items-center gap-1 shrink-0"
                title="刷新状态"
              >
                <RefreshCw size={12} /> 刷新
              </button>
            </div>

            {webStatus?.lastError && (
              <div className="rounded-xl border border-rose-500/45 bg-rose-950/35 px-4 py-3 text-rose-200">
                最近一次错误：{webStatus.lastError}
              </div>
            )}

            {/* 1. 运行控制与访问入口 */}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="font-medium text-zinc-100">服务控制与访问入口</div>
                <div className="flex items-center gap-2">
                  {!isWebBrowserMode() &&
                    (webStatus?.running ? (
                      <button
                        disabled={webBusy}
                        onClick={async () => {
                          setWebBusy(true);
                          try {
                            const st = await invoke<WebServerStatus>("web_server_stop");
                            setWebStatus(st);
                            onNotify("Web 远程工作台已停止");
                          } catch (err) {
                            onNotify(String(err));
                          } finally {
                            setWebBusy(false);
                          }
                        }}
                        className="px-3 py-1.5 rounded-lg bg-rose-600/90 hover:bg-rose-500 disabled:opacity-50 text-white font-medium flex items-center gap-1.5"
                      >
                        <Square size={12} /> 停止服务
                      </button>
                    ) : (
                      <button
                        disabled={webBusy || !webStatus?.hasPassword}
                        onClick={async () => {
                          setWebBusy(true);
                          try {
                            const st = await invoke<WebServerStatus>("web_server_start");
                            syncWebDrafts(st);
                            onNotify(`Web 远程工作台已启动（${st.boundAddr ?? ""}）`);
                          } catch (err) {
                            onNotify(String(err));
                            await refreshWebStatus(false);
                          } finally {
                            setWebBusy(false);
                          }
                        }}
                        className="px-3 py-1.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white font-medium flex items-center gap-1.5"
                        title={
                          webStatus?.hasPassword
                            ? "启动内嵌 Web 远程工作台"
                            : "请先在下方设置 Web 访问密码"
                        }
                      >
                        <Play size={12} /> 启动 Web 工作台
                      </button>
                    ))}
                  {webStatus && webStatus.activeSessions > 0 && (
                    <button
                      disabled={webBusy}
                      onClick={async () => {
                        setWebBusy(true);
                        try {
                          const count = await invoke<number>("web_server_kick_sessions");
                          onNotify(`已强制注销 ${count} 个浏览器登录会话`);
                          await refreshWebStatus(false);
                        } catch (err) {
                          onNotify(String(err));
                        } finally {
                          setWebBusy(false);
                        }
                      }}
                      className="px-2.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 text-amber-300 flex items-center gap-1"
                    >
                      <LogOut size={12} /> 踢出全部会话
                    </button>
                  )}
                </div>
              </div>

              {webStatus?.running && webStatus.accessUrls.length > 0 ? (
                <div className="space-y-1.5 pt-1">
                  {webStatus.accessUrls.map((url) => (
                    <div
                      key={url}
                      className="flex items-center justify-between gap-2 px-3 py-2 rounded-lg bg-zinc-950 border border-zinc-800"
                    >
                      <span className="font-mono text-sky-300 truncate select-text">{url}</span>
                      <div className="flex items-center gap-1.5 shrink-0">
                        <button
                          onClick={() => {
                            void navigator.clipboard?.writeText(url).catch(() => {});
                            void invoke("write_clipboard", { text: url }).catch(() => {});
                            onNotify(`已复制访问地址：${url}`);
                          }}
                          className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-200 flex items-center gap-1"
                        >
                          <Copy size={11} /> 复制
                        </button>
                        <a
                          href={url}
                          target="_blank"
                          rel="noreferrer"
                          className="px-2 py-1 rounded bg-sky-600/20 hover:bg-sky-600/35 text-sky-300 flex items-center gap-1"
                        >
                          <ExternalLink size={11} /> 打开
                        </a>
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <div className="text-zinc-500">
                  {webStatus?.hasPassword
                    ? "点击上方「启动 Web 工作台」即可在本机与局域网浏览器中直接打开 DeskHub。"
                    : "为保障公网/内网安全，首次启动前必须先在下方设置至少 6 位 Web 访问密码。"}
                </div>
              )}
            </div>

            {/* 2. Web 访问密码安全配置 */}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="flex items-center justify-between">
                <div>
                  <div className="font-medium text-zinc-100">Web 访问密码（强制安全认证）</div>
                  <div className="text-zinc-500">
                    使用 PBKDF2-HMAC-SHA256 (100,000 轮随机盐) 哈希存储，支持按 IP 指数冷却防爆破。
                  </div>
                </div>
                <span
                  className={`px-2 py-0.5 rounded-full text-[10px] border shrink-0 ${
                    webStatus?.hasPassword
                      ? "bg-emerald-950/60 text-emerald-300 border-emerald-700/50"
                      : "bg-amber-950/60 text-amber-300 border-amber-700/50"
                  }`}
                >
                  {webStatus?.hasPassword ? "已设置密码" : "尚未设置"}
                </span>
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <input
                  type="password"
                  value={webPwdNew}
                  onChange={(e) => setWebPwdNew(e.target.value)}
                  placeholder="输入新的 Web 访问密码（至少 6 位）"
                  className="px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                />
                <input
                  type="password"
                  value={webPwdConfirm}
                  onChange={(e) => setWebPwdConfirm(e.target.value)}
                  placeholder="再次确认新密码"
                  className="px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                />
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <label className="flex items-center gap-2 text-zinc-400 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={webKickOnPwdChange}
                    onChange={(e) => setWebKickOnPwdChange(e.target.checked)}
                  />
                  修改密码后立即踢出已登录的浏览器会话
                </label>
                <button
                  disabled={webBusy || webPwdNew.length < 6}
                  onClick={async () => {
                    if (webPwdNew !== webPwdConfirm) {
                      onNotify("两次输入的 Web 访问密码不一致");
                      return;
                    }
                    setWebBusy(true);
                    try {
                      const st = await invoke<WebServerStatus>("web_server_set_password", {
                        password: webPwdNew,
                        kickExisting: webKickOnPwdChange,
                      });
                      setWebStatus(st);
                      setWebPwdNew("");
                      setWebPwdConfirm("");
                      onNotify("Web 访问密码已安全保存");
                    } catch (err) {
                      onNotify(String(err));
                    } finally {
                      setWebBusy(false);
                    }
                  }}
                  className="px-3.5 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 text-white font-medium"
                >
                  保存访问密码
                </button>
              </div>
            </div>

            {/* 3. 监听地址、端口、自启与可选原生 TLS */}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="font-medium text-zinc-100">监听参数与原生 HTTPS（可选）</div>
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                <label className="space-y-1 sm:col-span-2">
                  <span className="text-zinc-400">监听网卡地址</span>
                  <div className="flex gap-1.5">
                    <input
                      value={webBindHost}
                      onChange={(e) => setWebBindHost(e.target.value)}
                      placeholder="0.0.0.0"
                      className="flex-1 px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                    />
                    <button
                      type="button"
                      onClick={() => setWebBindHost("0.0.0.0")}
                      className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-300 shrink-0"
                      title="监听所有网卡（局域网/公网直连）"
                    >
                      0.0.0.0
                    </button>
                    <button
                      type="button"
                      onClick={() => setWebBindHost("127.0.0.1")}
                      className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-300 shrink-0"
                      title="仅本机监听（推荐搭配 Nginx/Caddy/Cloudflare Tunnel 反代）"
                    >
                      127.0.0.1
                    </button>
                  </div>
                </label>
                <label className="space-y-1">
                  <span className="text-zinc-400">监听端口 (1–65535)</span>
                  <input
                    type="number"
                    min={1}
                    max={65535}
                    value={webPortDraft}
                    onChange={(e) => setWebPortDraft(e.target.value)}
                    className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                  />
                </label>
              </div>

              <label className="flex items-center justify-between gap-4 pt-1 cursor-pointer">
                <div>
                  <div className="font-medium">随 DeskHub 桌面端自动启动 Web 服务</div>
                  <div className="text-zinc-500">已设置访问密码时，下次打开 DeskHub 自动在后台拉起 Web 工作台</div>
                </div>
                <input
                  type="checkbox"
                  checked={webAutoStart}
                  onChange={(e) => setWebAutoStart(e.target.checked)}
                />
              </label>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 pt-1">
                <label className="space-y-1">
                  <span className="text-zinc-400">原生 HTTPS 证书链 PEM 路径（留空则走 HTTP）</span>
                  <div className="flex gap-1.5">
                    <input
                      value={webTlsCert}
                      onChange={(e) => setWebTlsCert(e.target.value)}
                      placeholder="例如 C:\certs\fullchain.pem"
                      className="flex-1 min-w-0 px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                    />
                    {!isWebBrowserMode() && (
                      <button
                        type="button"
                        onClick={async () => {
                          const p = await invoke<string | null>("pick_open_file", {
                            title: "选择 TLS 证书链 PEM",
                            extensions: ["pem", "crt", "cer"],
                          }).catch(() => null);
                          if (p) setWebTlsCert(p);
                        }}
                        className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-300 shrink-0"
                      >
                        浏览
                      </button>
                    )}
                  </div>
                </label>
                <label className="space-y-1">
                  <span className="text-zinc-400">原生 HTTPS 私钥 PEM 路径</span>
                  <div className="flex gap-1.5">
                    <input
                      value={webTlsKey}
                      onChange={(e) => setWebTlsKey(e.target.value)}
                      placeholder="例如 C:\certs\privkey.pem"
                      className="flex-1 min-w-0 px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                    />
                    {!isWebBrowserMode() && (
                      <button
                        type="button"
                        onClick={async () => {
                          const p = await invoke<string | null>("pick_open_file", {
                            title: "选择 TLS 私钥 PEM",
                            extensions: ["pem", "key"],
                          }).catch(() => null);
                          if (p) setWebTlsKey(p);
                        }}
                        className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-300 shrink-0"
                      >
                        浏览
                      </button>
                    )}
                  </div>
                </label>
              </div>

              <div className="flex items-center justify-between gap-2 pt-1">
                <span className="text-zinc-500">
                  {webStatus?.running
                    ? "若修改了端口或证书，请停止并重新启动服务使其生效。"
                    : "公网部署建议搭配 127.0.0.1 + Nginx / Caddy / Cloudflare Tunnel 终止 HTTPS。"}
                </span>
                <button
                  disabled={webBusy}
                  onClick={async () => {
                    const parsedPort = Math.max(1, Math.min(65535, Math.round(Number(webPortDraft) || 17888)));
                    setWebPortDraft(String(parsedPort));
                    setWebBusy(true);
                    try {
                      const st = await invoke<WebServerStatus>("web_server_save_config", {
                        config: {
                          bindHost: webBindHost.trim() || "0.0.0.0",
                          port: parsedPort,
                          autoStart: webAutoStart,
                          tlsCertPath: webTlsCert.trim(),
                          tlsKeyPath: webTlsKey.trim(),
                        },
                      });
                      syncWebDrafts(st);
                      onNotify("Web 工作台监听配置已保存");
                    } catch (err) {
                      onNotify(String(err));
                    } finally {
                      setWebBusy(false);
                    }
                  }}
                  className="px-3.5 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 text-white font-medium shrink-0"
                >
                  保存监听配置
                </button>
              </div>
            </div>

            {/* 4. 无头常驻与公网反代速查 */}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-2.5">
              <div className="font-medium text-zinc-100">无头服务器部署 & 公网 HTTPS 反代速查</div>
              <div className="space-y-1">
                <div className="text-zinc-400">1) 单文件无头常驻命令（无需打开桌面窗口，适合后台服务器/跳板机）：</div>
                <pre className="p-2.5 rounded-lg bg-zinc-950 border border-zinc-800 font-mono text-[11px] text-emerald-300 overflow-x-auto select-text">
                  {`DeskHub.exe --web --bind ${webBindHost || "0.0.0.0"}:${webPortDraft || "17888"}`}
                </pre>
              </div>
              <div className="space-y-1">
                <div className="text-zinc-400">2) Nginx / Caddy 反向代理公网 HTTPS（同时转发 HTTP + WebSocket 实时画面）：</div>
                <pre className="p-2.5 rounded-lg bg-zinc-950 border border-zinc-800 font-mono text-[11px] text-zinc-300 overflow-x-auto select-text">
{`# Caddyfile（自动申请 Let's Encrypt HTTPS 证书，最简 3 行）
deskhub.example.com {
    reverse_proxy 127.0.0.1:${webPortDraft || "17888"}
}

# Nginx 关键配置（确保 WebSocket 长连接与大文件 SFTP 上传畅通）
location / {
    proxy_pass http://127.0.0.1:${webPortDraft || "17888"};
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_read_timeout 3600s;
    client_max_body_size 512m;
}`}
                </pre>
              </div>
            </div>
          </>
        )}

        {tab === "general" && (
          <>
            <h2 className="text-base font-semibold">常规与连接策略</h2>
            {runtimeInfo?.isDpapiUnreadable && (
              <div className="rounded-xl border border-amber-500/45 bg-amber-950/35 px-4 py-3 flex items-center justify-between gap-3">
                <div className="text-amber-200 leading-relaxed">
                  检测到当前数据库包含来自其他 Windows 电脑/用户的 DPAPI 加密凭据，本机无法自动解密已存密码（连接时可交互输入，或前往「凭据库与主密码」清理重设）。
                </div>
                <button
                  onClick={() => setTab("vault")}
                  className="px-3 py-1.5 rounded-lg bg-amber-600 hover:bg-amber-500 text-white font-medium shrink-0"
                >
                  前往处理
                </button>
              </div>
            )}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-4">
              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">应用外观主题</div>
                  <div className="text-zinc-500">支持深色 / 浅色 / 跟随系统（终端与远程画布始终保持深色高对比度）</div>
                </div>
                <select
                  value={appSettings["ui.themePreference"] ?? "dark"}
                  onChange={(e) => void onSettingChanged("ui.themePreference", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="dark">深色主题</option>
                  <option value="light">浅色主题</option>
                  <option value="system">跟随系统</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">全局默认凭据档案</div>
                  <div className="text-zinc-500">当服务器及上级分组均未单独指定凭据时自动回退使用</div>
                </div>
                <select
                  value={(() => {
                    const raw = (appSettings["credentials.defaultProfileId"] ?? "")
                      .trim()
                      .replace(/^"+|"+$/g, "")
                      .toLowerCase();
                    if (!raw) return "";
                    const matched = (catalog?.credentials ?? []).find(
                      (c) => c.id.toLowerCase() === raw
                    );
                    return matched ? matched.id : raw;
                  })()}
                  onChange={(e) =>
                    void onSettingChanged("credentials.defaultProfileId", e.target.value)
                  }
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 max-w-[280px] shrink-0"
                >
                  <option value="">（不设全局默认）</option>
                  {(catalog?.credentials ?? []).map((c) => (
                    <option key={c.id} value={c.id}>
                      {c.name} ({c.username})
                    </option>
                  ))}
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">点击窗口关闭按钮 (×) 行为</div>
                  <div className="text-zinc-500">最小化按钮永远只最小化到任务栏，绝不误进托盘</div>
                </div>
                <select
                  value={appSettings["ui.closeAction"] ?? "ask"}
                  onChange={(e) => void onSettingChanged("ui.closeAction", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="ask">每次询问</option>
                  <option value="tray">隐藏到系统托盘</option>
                  <option value="exit">直接退出程序</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">RDP 意外断线自动重连</div>
                  <div className="text-zinc-500">被其他用户挤掉线(原因码 5)永不自动重连，避免死循环互踢</div>
                </div>
                <input
                  type="checkbox"
                  checked={isTruthy(appSettings["ui.autoReconnect.enabled"], true)}
                  onChange={(e) =>
                    void onSettingChanged("ui.autoReconnect.enabled", e.target.checked ? "1" : "0")
                  }
                />
              </div>

              <div className="grid grid-cols-2 gap-3 pl-3 border-l-2 border-zinc-800">
                <label className="space-y-1">
                  <span className="text-zinc-400">自动重连退避间隔（毫秒，逗号分隔）</span>
                  <input
                    value={reconnectDelaysDraft}
                    onChange={(e) => setReconnectDelaysDraft(e.target.value)}
                    onBlur={() => {
                      const parts = reconnectDelaysDraft
                        .split(/[,，]+/)
                        .map((s) => Math.floor(Number(s.trim())))
                        .filter((n) => Number.isFinite(n) && n > 0)
                        .map((n) => {
                          const ms = n < 500 ? n * 1000 : n;
                          return Math.max(500, Math.min(600_000, ms));
                        });
                      const cleaned = parts.length > 0 ? parts.join(",") : "5000,15000,60000";
                      setReconnectDelaysDraft(cleaned);
                      void onSettingChanged("ui.autoReconnect.delays", cleaned);
                    }}
                    placeholder="5000,15000,60000"
                    className="w-full px-2.5 py-1 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                  />
                </label>
                <label className="space-y-1">
                  <span className="text-zinc-400">最大重连次数 (1–10)</span>
                  <input
                    type="number"
                    min={1}
                    max={10}
                    value={reconnectMaxDraft}
                    onChange={(e) => setReconnectMaxDraft(e.target.value)}
                    onBlur={() => {
                      const clamped = String(Math.max(1, Math.min(10, Math.round(Number(reconnectMaxDraft) || 3))));
                      setReconnectMaxDraft(clamped);
                      void onSettingChanged("ui.autoReconnect.max", clamped);
                    }}
                    className="w-full px-2.5 py-1 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                  />
                </label>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">会话意外断开播放系统提示音</div>
                  <div className="text-zinc-500">使用 Win32 MessageBeep，600ms 冷却防重复播报</div>
                </div>
                <input
                  type="checkbox"
                  checked={isTruthy(appSettings["ui.soundOnDisconnect"], true)}
                  onChange={(e) =>
                    void onSettingChanged("ui.soundOnDisconnect", e.target.checked ? "1" : "0")
                  }
                />
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">默认 AI 运维安全模式</div>
                  <div className="text-zinc-500">新建 SSH 工作台时自动套用的 Pi Agent 审批级别</div>
                </div>
                <select
                  value={appSettings["ui.aiSafetyMode"] ?? "copilot"}
                  onChange={(e) => void onSettingChanged("ui.aiSafetyMode", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="readonly">只读诊断 (Readonly)</option>
                  <option value="copilot">协同审批 (Copilot · 推荐)</option>
                  <option value="autonomous">自动执行 (Autonomous · 高危仍拦截)</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">批量连接并发上限 (1–20)</div>
                  <div className="text-zinc-500">右键整组批量连接时的并发建连窗口大小</div>
                </div>
                <input
                  type="number"
                  min={1}
                  max={20}
                  value={batchConcDraft}
                  onChange={(e) => setBatchConcDraft(e.target.value)}
                  onBlur={() => {
                    const clamped = String(Math.max(1, Math.min(20, Math.round(Number(batchConcDraft) || 5))));
                    setBatchConcDraft(clamped);
                    void onSettingChanged("ui.batchConnectConcurrency", clamped);
                  }}
                  className="w-20 px-2 py-1 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                />
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">沉浸全屏悬浮栏方位</div>
                  <div className="text-zinc-500">主窗口内部 DOM 渲染，零 Airspace 遮挡与残留</div>
                </div>
                <select
                  value={appSettings["ui.barPosition"] ?? "top"}
                  onChange={(e) => void onSettingChanged("ui.barPosition", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="top">顶部居中</option>
                  <option value="left">左侧竖排</option>
                  <option value="right">右侧竖排</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">沉浸全屏悬浮栏触发模式</div>
                  <div className="text-zinc-500">边缘微缩把手或隐形热区悬停呼出（把手支持滚轮切标签）</div>
                </div>
                <select
                  value={appSettings["ui.barTriggerMode"] ?? "handle"}
                  onChange={(e) => void onSettingChanged("ui.barTriggerMode", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="handle">边缘微缩把手</option>
                  <option value="hotspot">隐形热区</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">沉浸全屏目标显示器</div>
                  <div className="text-zinc-500">支持多屏指定全屏落点（默认跟随当前窗口所在屏）</div>
                </div>
                <select
                  value={appSettings["ui.fullscreenMonitor"] ?? "auto"}
                  onChange={(e) => void onSettingChanged("ui.fullscreenMonitor", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="auto">跟随当前显示器</option>
                  {(runtimeInfo?.monitors ?? []).map((m, idx) => (
                    <option key={idx} value={String(idx)}>
                      显示器 #{idx + 1} ({m.bounds.right - m.bounds.left}×{m.bounds.bottom - m.bounds.top})
                    </option>
                  ))}
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">底部状态栏显示模式</div>
                  <div className="text-zinc-500">自动模式在存在活动远程会话时隐藏状态栏以最大化画布面积</div>
                </div>
                <select
                  value={appSettings["ui.showStatusBar"] ?? "always"}
                  onChange={(e) => void onSettingChanged("ui.showStatusBar", e.target.value)}
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 shrink-0"
                >
                  <option value="always">始终显示</option>
                  <option value="auto">自动（有会话时隐藏）</option>
                  <option value="never">隐藏</option>
                </select>
              </div>

              <div className="flex items-center justify-between gap-4">
                <div>
                  <div className="font-medium">启动时自动恢复上次打开的远程标签</div>
                  <div className="text-zinc-500">凭据库解锁后自动按并发上限重连上次活动服务器</div>
                </div>
                <input
                  type="checkbox"
                  checked={isTruthy(appSettings["ui.restoreTabsOnStart"], false)}
                  onChange={(e) =>
                    void onSettingChanged("ui.restoreTabsOnStart", e.target.checked ? "1" : "0")
                  }
                />
              </div>
            </div>

            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="font-medium text-zinc-100">本地目录快捷访问</div>
              <div className="flex flex-wrap gap-2">
                {(
                  [
                    { kind: "data", label: "打开数据目录 (data/)" },
                    { kind: "logs", label: "打开日志目录 (logs/)" },
                    { kind: "screenshots", label: "打开截图目录 (screenshots/)" },
                  ] as const
                ).map((btn) => (
                  <button
                    key={btn.kind}
                    onClick={async () => {
                      try {
                        const opened = await invoke<string>("open_folder_in_explorer", {
                          kind: btn.kind,
                        });
                        onNotify(`已打开目录：${opened}`);
                      } catch (err) {
                        onNotify(String(err));
                      }
                    }}
                    className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 flex items-center gap-1.5"
                  >
                    <FolderOpen size={13} /> {btn.label}
                  </button>
                ))}
              </div>
            </div>

            {runtimeInfo && (
              <div className="rounded-xl border border-zinc-800 bg-zinc-900/40 p-4 space-y-1.5 font-mono text-[11px] text-zinc-400">
                <div className="text-xs font-sans font-semibold text-zinc-200 pb-1">
                  关于 DeskHub v{runtimeInfo.appVersion} (Rust Native · Zero .NET)
                </div>
                <div>软件版本：v{runtimeInfo.appVersion}</div>
                <div>RDP 引擎：{runtimeInfo.rdpEngineName} (real={String(runtimeInfo.rdpIsRealEngine)})</div>
                <div>SSH / SFTP / Pi AI：纯 Rust russh + russh-sftp + OpenAI SSE 工具循环</div>
                <div>KRP 云端特性禁用：{String(runtimeInfo.krpCloudDisabled)}（纯局域网+自建中继）</div>
                <div>SQLite Schema 版本：v{runtimeInfo.schemaVersion}（兼容旧版 v1–v4 自动无损升级）</div>
                <div className="break-all">数据库路径：{runtimeInfo.databasePath}</div>
              </div>
            )}
          </>
        )}

        {tab === "vault" && (
          <>
            <h2 className="text-base font-semibold">凭据库加密与主密码</h2>
            {runtimeInfo?.isDpapiUnreadable && (
              <div className="rounded-xl border border-rose-500/50 bg-rose-950/40 p-4 space-y-2.5">
                <div className="font-semibold text-rose-300">
                  检测到此数据库来自另一台电脑或不同的 Windows 账户（DPAPI 密钥槽不可解密）
                </div>
                <p className="text-zinc-300 leading-relaxed">
                  Windows DPAPI 免密模式与本机账户强绑定。你可以继续直接连接服务器（连接时将自动弹出输入账号密码窗口），
                  或点击下方按钮为本机重建新的免密凭据槽（会清空无法解密的旧密文，完整保留全部服务器、分组、用户名与中继节点）。
                </p>
                <button
                  onClick={async () => {
                    if (
                      !window.confirm(
                        "确认重建本机免密凭据槽？原电脑加密保存的旧密码密文将被清空，但全部服务器、分组和用户名会完整保留。"
                      )
                    ) {
                      return;
                    }
                    try {
                      await invoke("reset_dpapi_vault");
                      await onRefreshAll();
                      onNotify("已为本机重建免密凭据槽，现在可正常保存新密码或开启主密码保护。");
                    } catch (err) {
                      onNotify(`重建失败：${String(err)}`);
                    }
                  }}
                  className="px-3.5 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 text-white font-medium"
                >
                  重置本机免密凭据槽（保留服务器与分组）
                </button>
              </div>
            )}
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="text-zinc-300">
                当前保护模式：
                <span className="ml-1 font-semibold text-sky-400">
                  {runtimeInfo?.isDpapiMode
                    ? "Windows DPAPI 免密模式（仅当前 Windows 账户可解密）"
                    : "主密码保护模式（AES-256-GCM + PBKDF2-SHA256 600,000 次）"}
                </span>
              </div>

              {runtimeInfo?.isDpapiMode ? (
                <div className="space-y-2 pt-2">
                  <input
                    type="password"
                    value={masterPwd}
                    onChange={(e) => setMasterPwd(e.target.value)}
                    placeholder="设置新主密码（建议 12 位以上）..."
                    className="w-full px-3 py-2 rounded-lg bg-zinc-950 border border-zinc-700"
                  />
                  <button
                    onClick={async () => {
                      try {
                        const rk = await invoke<string>("enable_master_password", {
                          masterPassword: masterPwd,
                        });
                        setRecoveryKeyShown(rk);
                        setMasterPwd("");
                        await onRefreshAll();
                        onNotify("主密码已启用！请务必抄录下方恢复密钥。");
                      } catch (err) {
                        onNotify(String(err));
                      }
                    }}
                    className="px-4 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white"
                  >
                    启用主密码并生成恢复密钥
                  </button>
                </div>
              ) : (
                <div className="space-y-2 pt-2">
                  <input
                    type="password"
                    value={oldMasterPwd}
                    onChange={(e) => setOldMasterPwd(e.target.value)}
                    placeholder="当前主密码（若通过恢复密钥解锁，可留空直接重置或切回免密）..."
                    className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                  />
                  <input
                    type="password"
                    value={masterPwd}
                    onChange={(e) => setMasterPwd(e.target.value)}
                    placeholder="新主密码（改密或重置时填写）..."
                    className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                  />
                  <div className="flex gap-2">
                    <button
                      onClick={async () => {
                        try {
                          const rk = await invoke<string>("change_master_password", {
                            oldPassword: oldMasterPwd,
                            newPassword: masterPwd,
                          });
                          setRecoveryKeyShown(rk);
                          setOldMasterPwd("");
                          setMasterPwd("");
                          onNotify("主密码修改成功，已刷新恢复密钥");
                        } catch (err) {
                          onNotify(String(err));
                        }
                      }}
                      className="px-3 py-1.5 rounded-lg bg-sky-600 text-white"
                    >
                      修改 / 重置主密码
                    </button>
                    <button
                      onClick={async () => {
                        try {
                          await invoke("disable_master_password", {
                            currentPassword: oldMasterPwd,
                          });
                          setOldMasterPwd("");
                          await onRefreshAll();
                          onNotify("已切换回 Windows DPAPI 免密模式");
                        } catch (err) {
                          onNotify(String(err));
                        }
                      }}
                      className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 text-amber-300"
                    >
                      切换回免密模式
                    </button>
                  </div>
                </div>
              )}

              {recoveryKeyShown && (
                <div className="p-3 rounded-lg bg-amber-950/50 border border-amber-500/50 space-y-1">
                  <div className="font-semibold text-amber-300">请立即妥善保存恢复密钥（仅展示一次）：</div>
                  <div className="font-mono text-sm text-zinc-100 select-all break-all">
                    {recoveryKeyShown}
                  </div>
                </div>
              )}
            </div>
          </>
        )}

        {tab === "ai" && (
          <>
            <h2 className="text-base font-semibold">Pi AI 运维服务商配置（OpenAI 兼容协议）</h2>
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <label className="block space-y-1">
                <span className="text-zinc-400">API Base URL</span>
                <input
                  value={ai.baseUrl}
                  onChange={(e) => setAi({ ...ai, baseUrl: e.target.value })}
                  placeholder="https://api.deepseek.com/v1"
                  className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                />
              </label>
              <label className="block space-y-1">
                <span className="text-zinc-400">API Key（使用 Windows DPAPI 加密存储，兼容原 .NET 配置）</span>
                <input
                  type="password"
                  value={ai.apiKey}
                  onChange={(e) => setAi({ ...ai, apiKey: e.target.value })}
                  placeholder="sk-..."
                  className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                />
              </label>
              <div className="grid grid-cols-3 gap-2">
                <label className="space-y-1 col-span-2">
                  <span className="text-zinc-400">模型名称</span>
                  <input
                    list="ai-models-datalist"
                    value={ai.model}
                    onChange={(e) => setAi({ ...ai, model: e.target.value })}
                    className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                  />
                  <datalist id="ai-models-datalist">
                    {models.map((m) => (
                      <option key={m} value={m} />
                    ))}
                  </datalist>
                </label>
                <label className="space-y-1">
                  <span className="text-zinc-400">上下文窗口 Tokens</span>
                  <input
                    type="number"
                    min={4096}
                    max={1048576}
                    value={aiCtxDraft}
                    onChange={(e) => setAiCtxDraft(e.target.value)}
                    onBlur={() => {
                      const raw = Math.floor(Number(aiCtxDraft));
                      const clamped = Number.isFinite(raw)
                        ? Math.max(4096, Math.min(1_048_576, raw))
                        : 128000;
                      setAiCtxDraft(String(clamped));
                      setAi((prev) => ({ ...prev, contextWindowTokens: clamped }));
                    }}
                    className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                  />
                </label>
              </div>
              <label className="block space-y-1">
                <span className="text-zinc-400">思考强度 reasoning_effort（留空则不发送该字段，红线 #25）</span>
                <select
                  value={ai.reasoning}
                  onChange={(e) => setAi({ ...ai, reasoning: e.target.value })}
                  className="w-full px-3 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                >
                  <option value="">（留空不发送）</option>
                  <option value="low">low</option>
                  <option value="medium">medium</option>
                  <option value="high">high</option>
                </select>
              </label>
              <div className="flex items-center gap-2 pt-1">
                <button
                  disabled={aiBusy}
                  onClick={async () => {
                    setAiBusy(true);
                    try {
                      const list = await invoke<string[]>("list_ai_models", {
                        baseUrl: ai.baseUrl,
                        apiKey: ai.apiKey,
                      });
                      setModels(list);
                      onNotify(`拉取到 ${list.length} 个模型`);
                    } catch (err) {
                      onNotify(String(err));
                    } finally {
                      setAiBusy(false);
                    }
                  }}
                  className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 flex items-center gap-1"
                >
                  <RefreshCw size={12} /> 拉取模型列表
                </button>
                <button
                  disabled={aiBusy}
                  onClick={async () => {
                    setAiBusy(true);
                    try {
                      const reply = await invoke<string>("test_ai_connection", { settings: ai });
                      onNotify(`连通性测试通过：${reply}`);
                    } catch (err) {
                      onNotify(`测试失败：${String(err)}`);
                    } finally {
                      setAiBusy(false);
                    }
                  }}
                  className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
                >
                  测试连接
                </button>
                <button
                  onClick={async () => {
                    const parsedCtx = Math.floor(Number(aiCtxDraft));
                    const clampedCtx = Number.isFinite(parsedCtx)
                      ? Math.max(4096, Math.min(1_048_576, parsedCtx))
                      : 128000;
                    setAiCtxDraft(String(clampedCtx));
                    setAi((prev) => ({ ...prev, contextWindowTokens: clampedCtx }));
                    try {
                      await invoke("save_ai_settings", {
                        settings: {
                          ...ai,
                          contextWindowTokens: clampedCtx,
                        },
                      });
                      onNotify("AI 运维配置已加密保存");
                    } catch (err) {
                      onNotify(`保存 AI 配置失败：${String(err)}`);
                    }
                  }}
                  className="ml-auto px-4 py-1.5 rounded-lg bg-violet-600 hover:bg-violet-500 text-white font-medium"
                >
                  保存配置
                </button>
              </div>
            </div>
          </>
        )}

        {tab === "danger" && (
          <>
            <h2 className="text-base font-semibold">SSH / AI 高危命令拦截规则（红线 #16）</h2>
            <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-3">
              <div className="font-medium text-zinc-100">新增自定义正则拦截规则</div>
              <div className="grid grid-cols-2 gap-2">
                <input
                  value={newRuleName}
                  onChange={(e) => setNewRuleName(e.target.value)}
                  placeholder="规则名称（如：禁止清空生产 Redis）"
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                />
                <input
                  value={newRulePattern}
                  onChange={(e) => setNewRulePattern(e.target.value)}
                  placeholder="正则表达式（如：(?i)redis-cli.*flushall）"
                  className="px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                />
              </div>
              <div className="flex items-center gap-2">
                <input
                  value={newRuleDesc}
                  onChange={(e) => setNewRuleDesc(e.target.value)}
                  placeholder="风险说明（拦截弹窗内展示）"
                  className="flex-1 px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                />
                <label className="flex items-center gap-1.5 shrink-0 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={newRuleCritical}
                    onChange={(e) => setNewRuleCritical(e.target.checked)}
                  />
                  <span>极高危</span>
                </label>
                <button
                  onClick={async () => {
                    if (!newRuleName.trim() || !newRulePattern.trim()) {
                      onNotify("请填写规则名称和正则表达式");
                      return;
                    }
                    try {
                      await invoke("validate_danger_regex", { pattern: newRulePattern.trim() });
                    } catch (err) {
                      onNotify(String(err));
                      return;
                    }
                    const next: CustomDangerRule[] = [
                      ...customDangerRules,
                      {
                        id: crypto.randomUUID(),
                        name: newRuleName.trim(),
                        pattern: newRulePattern.trim(),
                        description: newRuleDesc.trim() || "命中自定义高危命令规则。",
                        critical: newRuleCritical,
                        enabled: true,
                      },
                    ];
                    await saveCustomDangerRules(next);
                    setNewRuleName("");
                    setNewRulePattern("");
                    setNewRuleDesc("");
                    onNotify("自定义高危命令规则已保存并实时生效");
                  }}
                  className="px-3 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white flex items-center gap-1 shrink-0"
                >
                  <Plus size={12} /> 添加规则
                </button>
              </div>
            </div>

            {customDangerRules.length > 0 && (
              <div className="rounded-xl border border-zinc-800 divide-y divide-zinc-800">
                <div className="px-3 py-2 bg-zinc-900/60 font-medium text-zinc-300">
                  自定义规则 ({customDangerRules.length})
                </div>
                {customDangerRules.map((r) => (
                  <div key={r.id} className="px-3 py-2.5 flex items-center justify-between gap-3">
                    <div className="min-w-0 space-y-0.5">
                      <div className="flex items-center gap-2">
                        <span className="font-medium text-zinc-100">{r.name}</span>
                        <span
                          className={`px-1.5 py-0.5 rounded text-[10px] ${
                            r.critical
                              ? "bg-rose-500/20 text-rose-300"
                              : "bg-amber-500/20 text-amber-300"
                          }`}
                        >
                          {r.critical ? "极高危" : "高危"}
                        </span>
                      </div>
                      <div className="font-mono text-[11px] text-zinc-400 truncate">{r.pattern}</div>
                      <div className="text-[11px] text-zinc-500">{r.description}</div>
                    </div>
                    <div className="flex items-center gap-2 shrink-0">
                      <input
                        type="checkbox"
                        checked={r.enabled}
                        onChange={(e) => {
                          const next = customDangerRules.map((item) =>
                            item.id === r.id ? { ...item, enabled: e.target.checked } : item
                          );
                          void saveCustomDangerRules(next);
                        }}
                      />
                      <button
                        onClick={() => {
                          const next = customDangerRules.filter((item) => item.id !== r.id);
                          void saveCustomDangerRules(next);
                        }}
                        className="p-1.5 rounded hover:bg-rose-950 text-rose-400"
                        title="删除规则"
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}

            <div className="rounded-xl border border-zinc-800 divide-y divide-zinc-800">
              <div className="px-3 py-2 bg-zinc-900/60 font-medium text-zinc-300">
                内置核心拦截规则（共 {builtinRules.length} 条，强制启用）
              </div>
              {builtinRules.map((r) => (
                <div key={r.id} className="px-3 py-2 space-y-0.5">
                  <div className="flex items-center gap-2">
                    <span className="font-medium text-zinc-200">{r.name}</span>
                    <span
                      className={`px-1.5 py-0.5 rounded text-[10px] ${
                        r.critical
                          ? "bg-rose-500/20 text-rose-300"
                          : "bg-amber-500/20 text-amber-300"
                      }`}
                    >
                      {r.critical ? "极高危" : "警示"}
                    </span>
                  </div>
                  <div className="font-mono text-[10px] text-zinc-500 truncate">{r.pattern}</div>
                  <div className="text-[11px] text-zinc-400">{r.description}</div>
                </div>
              ))}
            </div>
          </>
        )}

        {tab === "data" && (
          <>
            <h2 className="text-base font-semibold">数据导入导出与全库迁移包</h2>
            <div className="grid grid-cols-2 gap-3">
              <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-2">
                <div className="font-medium">RDCMan (.rdg) 导入</div>
                <p className="text-zinc-500">自动解析分组层级并用 Win32 DPAPI 解密本机保存的密码。</p>
                <button
                  onClick={async () => {
                    try {
                      const path = await invoke<string | null>("pick_open_file", {
                        title: "选择 RDCMan .rdg 文件",
                        extensions: ["rdg"],
                      });
                      if (!path) return;
                      const rep = await invoke<{
                        groupsCreated: number;
                        serversCreated: number;
                        passwordsImported: number;
                        passwordsUndecryptable?: number;
                        warnings?: string[];
                      }>("import_rdg_file", { path, targetParentGroupId: null });
                      const und = rep.passwordsUndecryptable ?? 0;
                      const warnCnt = rep.warnings?.length ?? 0;
                      onNotify(
                        `RDG 导入完成：${rep.groupsCreated} 组 / ${rep.serversCreated} 台 / ${rep.passwordsImported} 密码${
                          und > 0 ? `（${und} 项密码非本机 DPAPI 无法解密，连接时可手动补填）` : ""
                        }${warnCnt > 0 ? ` · ${warnCnt} 条提醒` : ""}`
                      );
                    } catch (err) {
                      onNotify(`RDG 导入失败：${String(err)}`);
                    }
                  }}
                  className="px-3 py-1.5 rounded-lg bg-sky-600 text-white flex items-center gap-1.5"
                >
                  <Upload size={13} /> 导入 .rdg
                </button>
              </div>

              <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-2">
                <div className="font-medium">加密迁移包 (.deskhubbk)</div>
                <p className="text-zinc-500">SQLite 在线一致性快照 + SHA-256 校验，兼容老 .NET 版迁移包。</p>
                <div className="flex gap-2">
                  <button
                    onClick={async () => {
                      try {
                        const path = await invoke<string | null>("pick_save_file", {
                          title: "导出 DeskHub 迁移包",
                          defaultName: "deskhub-backup.deskhubbk",
                          extensions: ["deskhubbk"],
                        });
                        if (!path) return;
                        await invoke("export_migration_package", { path });
                        onNotify(`迁移包已导出：${path}`);
                      } catch (err) {
                        onNotify(`导出迁移包失败：${String(err)}`);
                      }
                    }}
                    className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 flex items-center gap-1"
                  >
                    <Download size={13} /> 导出
                  </button>
                  <button
                    onClick={async () => {
                      const path = await invoke<string | null>("pick_open_file", {
                        title: "导入 .deskhubbk 迁移包",
                        extensions: ["deskhubbk"],
                      });
                      if (!path) return;
                      setMigrationPromptPath(path);
                      setMigrationPromptPwd("");
                    }}
                    className="px-3 py-1.5 rounded-lg bg-sky-600 text-white flex items-center gap-1"
                  >
                    <Upload size={13} /> 导入
                  </button>
                </div>
              </div>

              <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-2">
                <div className="font-medium">脱敏资产 CSV / JSON</div>
                <p className="text-zinc-500">红线 #6：资产导出文件永远不包含任何明文密码。</p>
                <div className="flex gap-2">
                  <button
                    onClick={async () => {
                      try {
                        const path = await invoke<string | null>("pick_save_file", {
                          title: "导出服务器 JSON",
                          defaultName: "deskhub-servers.json",
                          extensions: ["json"],
                        });
                        if (path) {
                          await invoke("export_servers_file", { path, format: "json" });
                          onNotify(`已导出 JSON：${path}`);
                        }
                      } catch (err) {
                        onNotify(`导出 JSON 失败：${String(err)}`);
                      }
                    }}
                    className="px-2.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
                  >
                    导出 JSON
                  </button>
                  <button
                    onClick={async () => {
                      try {
                        const path = await invoke<string | null>("pick_save_file", {
                          title: "导出服务器 CSV",
                          defaultName: "deskhub-servers.csv",
                          extensions: ["csv"],
                        });
                        if (path) {
                          await invoke("export_servers_file", { path, format: "csv" });
                          onNotify(`已导出 CSV：${path}`);
                        }
                      } catch (err) {
                        onNotify(`导出 CSV 失败：${String(err)}`);
                      }
                    }}
                    className="px-2.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
                  >
                    导出 CSV
                  </button>
                  <button
                    onClick={async () => {
                      const path = await invoke<string | null>("pick_open_file", {
                        title: "选择服务器清单 (CSV / JSON)",
                        extensions: ["csv", "json"],
                      });
                      if (!path) return;
                      try {
                        const prev = await invoke<Omit<ImportPreviewData, "path">>(
                          "preview_servers_import_file",
                          { path }
                        );
                        setImportPreview({ path, ...prev });
                      } catch (err) {
                        onNotify(`解析清单失败：${String(err)}`);
                      }
                    }}
                    className="px-2.5 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white"
                  >
                    导入 CSV / JSON...
                  </button>
                </div>
              </div>

              <div className="rounded-xl border border-zinc-800 bg-zinc-900/60 p-4 space-y-2">
                <div className="font-medium">18 项界面偏好包（原子导入）</div>
                <p className="text-zinc-500">仅导出安全白名单偏好，任一项校验不通过整包原子拒绝。</p>
                <div className="flex gap-2">
                  <button
                    onClick={async () => {
                      try {
                        const path = await invoke<string | null>("pick_save_file", {
                          title: "导出偏好包",
                          defaultName: "deskhub-preferences.json",
                          extensions: ["json"],
                        });
                        if (path) {
                          const n = await invoke<number>("export_preferences_file", { path });
                          onNotify(`已导出 ${n} 项偏好设置`);
                        }
                      } catch (err) {
                        onNotify(`导出偏好失败：${String(err)}`);
                      }
                    }}
                    className="px-2.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
                  >
                    导出偏好
                  </button>
                  <button
                    onClick={async () => {
                      try {
                        const path = await invoke<string | null>("pick_open_file", {
                          title: "导入偏好包",
                          extensions: ["json"],
                        });
                        if (path) {
                          const res = await invoke<{ applied: number; rejectedEntries: string[] }>(
                            "import_preferences_file",
                            { path }
                          );
                          onNotify(
                            res.rejectedEntries.length > 0
                              ? `偏好包被拒绝：${res.rejectedEntries.join("; ")}`
                              : `已原子应用 ${res.applied} 项偏好`
                          );
                          await onRefreshAll();
                        }
                      } catch (err) {
                        onNotify(`导入偏好失败：${String(err)}`);
                      }
                    }}
                    className="px-2.5 py-1.5 rounded-lg bg-sky-600 text-white"
                  >
                    导入偏好
                  </button>
                </div>
              </div>
            </div>
          </>
        )}

        {tab === "hosts" && (
          <div className="space-y-6">
            <div className="space-y-2.5">
              <h2 className="text-base font-semibold">SSH 已知主机指纹 (KnownHosts)</h2>
              <div className="rounded-xl border border-zinc-800 divide-y divide-zinc-800">
                {(catalog?.knownHosts ?? []).map((kh) => (
                  <div key={`${kh.host}:${kh.port}`} className="flex items-center justify-between p-3">
                    <div className="min-w-0 font-mono">
                      <div className="text-zinc-100">
                        {kh.host}:{kh.port} ({kh.keyTypeName})
                      </div>
                      <div className="text-[11px] text-zinc-400 truncate">{kh.fingerprint}</div>
                    </div>
                    <button
                      onClick={() =>
                        void invoke("delete_known_host", { host: kh.host, port: kh.port })
                          .then(() => onNotify(`已移除 SSH 主机指纹：${kh.host}:${kh.port}`))
                          .catch((e) => onNotify(`移除失败：${String(e)}`))
                      }
                      className="p-1.5 rounded hover:bg-rose-950 text-rose-400"
                      title="移除此 SSH 主机指纹"
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                ))}
                {(catalog?.knownHosts.length ?? 0) === 0 && (
                  <div className="p-6 text-center text-zinc-500">暂无已信任的 SSH 主机指纹</div>
                )}
              </div>
            </div>

            <div className="space-y-2.5">
              <div>
                <h2 className="text-base font-semibold">KuKu Remote (KRP) 已钉扎主机身份 (Ed25519)</h2>
                <p className="text-zinc-500 mt-0.5">
                  首次建立 E2EE 会话时自动钉扎被控端 Ed25519 公钥；若目标重装系统导致指纹变更，可在此移除旧记录重新信任。
                </p>
              </div>
              <div className="rounded-xl border border-zinc-800 divide-y divide-zinc-800">
                {(catalog?.krpKnownHosts ?? []).map((kh) => (
                  <div key={kh.hostId} className="flex items-center justify-between p-3 gap-3">
                    <div className="min-w-0 font-mono">
                      <div className="text-zinc-100 flex items-center gap-2">
                        <span className="font-sans font-medium truncate">{kh.name}</span>
                        <span className="text-[10px] px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-400">
                          {kh.fingerprint}
                        </span>
                      </div>
                      <div className="text-[11px] text-zinc-400 truncate">
                        Host ID: {kh.hostId} · 首次信任：{kh.firstTrustedAt.slice(0, 19).replace("T", " ")}
                      </div>
                    </div>
                    <button
                      onClick={() =>
                        void invoke("delete_krp_known_host", { hostId: kh.hostId })
                          .then(() => onNotify(`已移除 KRP 主机钉扎：${kh.name}`))
                          .catch((e) => onNotify(String(e)))
                      }
                      className="p-1.5 rounded hover:bg-rose-950 text-rose-400 shrink-0"
                      title="解除此 KRP 主机 Ed25519 钉扎"
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                ))}
                {(catalog?.krpKnownHosts.length ?? 0) === 0 && (
                  <div className="p-6 text-center text-zinc-500">
                    暂无已钉扎的 KuKu Remote 主机身份（首次连接后自动记录）
                  </div>
                )}
              </div>
            </div>
          </div>
        )}

        {tab === "audit" && (
          <>
            <h2 className="text-base font-semibold">安全审计日志（已自动脱敏，红线 #6）</h2>
            <div className="rounded-xl border border-zinc-800 divide-y divide-zinc-800 font-mono text-[11px]">
              {audits.map((a) => (
                <div key={a.id} className="px-3 py-2 flex items-center justify-between gap-2">
                  <span className="text-zinc-500 shrink-0">{a.at.slice(0, 19).replace("T", " ")}</span>
                  <span className="text-sky-300">{a.action}</span>
                  <span className="text-zinc-400 truncate flex-1">{a.targetId ?? "-"}</span>
                  <span className="text-emerald-400">{a.result}</span>
                </div>
              ))}
            </div>
          </>
        )}
      </div>

      {importPreview && (
        <ImportPreviewModal
          preview={importPreview}
          onClose={() => setImportPreview(null)}
          onImported={(res) => {
            onNotify(
              `清单导入完成：新增 ${res.created} 台 / 更新 ${res.updated} 台 / 跳过 ${res.skipped} 台`
            );
            void onRefreshAll();
          }}
        />
      )}

      {migrationPromptPath && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
          <form
            onSubmit={async (e) => {
              e.preventDefault();
              if (migrationImporting) return;
              const targetPath = migrationPromptPath;
              const pwd = migrationPromptPwd;
              setMigrationImporting(true);
              try {
                const rep = await invoke<{ note: string }>("import_migration_package", {
                  path: targetPath,
                  masterPassword: pwd || null,
                });
                setMigrationPromptPath(null);
                setMigrationPromptPwd("");
                onNotify(rep.note);
                await onRefreshAll();
              } catch (err) {
                onNotify(String(err));
              } finally {
                setMigrationImporting(false);
              }
            }}
            className="w-[440px] max-w-[94vw] rounded-2xl border border-zinc-700 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200"
          >
            <h3 className="text-sm font-semibold">导入加密迁移包 (.deskhubbk)</h3>
            <div className="font-mono text-[11px] text-zinc-400 break-all bg-zinc-950 border border-zinc-800 rounded-lg px-2.5 py-1.5">
              {migrationPromptPath}
            </div>
            <p className="text-zinc-400 leading-relaxed">
              若该迁移包启用了主密码，请输入原主密码以自动解锁并校验凭据库；若为免密迁移包，请留空直接确认。
            </p>
            <input
              type="password"
              autoFocus
              value={migrationPromptPwd}
              onChange={(e) => setMigrationPromptPwd(e.target.value)}
              placeholder="输入原主密码（免密模式留空）"
              className="w-full px-3 py-2 rounded-lg bg-zinc-950 border border-zinc-700"
            />
            <div className="flex justify-end gap-2 pt-1">
              <button
                type="button"
                disabled={migrationImporting}
                onClick={() => {
                  setMigrationPromptPath(null);
                  setMigrationPromptPwd("");
                }}
                className="px-3.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 disabled:opacity-50"
              >
                取消
              </button>
              <button
                type="submit"
                disabled={migrationImporting}
                className="px-4 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 text-white font-medium"
              >
                {migrationImporting ? "校验导入中..." : "确认导入"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
};
