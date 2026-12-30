import React, { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertTriangle,
  Eye,
  EyeOff,
  KeyRound,
  Pencil,
  Plus,
  Radar,
  Search,
  Server,
  ShieldAlert,
  ShieldCheck,
  Trash2,
  Wifi,
  X,
} from "lucide-react";
import {
  effectiveProtocol,
  parseHostPort,
  type CatalogSnapshot,
  type ConnectionProtocol,
  type KrpAuthPendingEvent,
  type KrpDiscoveredPeer,
  type KrpHostKeyChangedNotice,
  type KrpRelayProbeView,
  type OsType,
  type ServerGroup,
  type ServerItem,
  type SshAuthType,
} from "../types";

function useEscapeClose(onClose: () => void, enabled = true) {
  useEffect(() => {
    if (!enabled) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, enabled]);
}

// =========================================================================
// 1. 服务器添加/编辑弹窗（红线 #30：提交中仅置 Loading，仅后端成功后才关闭，失败保留全部输入并标红）
// =========================================================================

export const ServerEditModal: React.FC<{
  catalog: CatalogSnapshot;
  initial?: ServerItem | null;
  defaultGroupId?: string;
  onClose: () => void;
  onSaved: () => void;
}> = ({ catalog, initial, defaultGroupId, onClose, onSaved }) => {
  const parsedSettings = (() => {
    try {
      return initial?.settingsJson ? JSON.parse(initial.settingsJson) : {};
    } catch {
      return {};
    }
  })();

  const parsedTags = (() => {
    try {
      const arr = initial?.tagsJson ? JSON.parse(initial.tagsJson) : [];
      return Array.isArray(arr) ? arr.filter((x): x is string => typeof x === "string").join(", ") : "";
    } catch {
      return "";
    }
  })();

  const [name, setName] = useState(initial?.name ?? "");
  const [host, setHost] = useState(initial?.host ?? "");
  const [port, setPort] = useState(String(initial?.port ?? 3389));
  const [osType, setOsType] = useState<OsType>(initial?.osType ?? "Windows");
  const [protocol, setProtocol] = useState<ConnectionProtocol>(initial?.protocol ?? "Auto");
  const [groupId, setGroupId] = useState(
    initial?.groupId ?? defaultGroupId ?? catalog.groups[0]?.id ?? ""
  );
  const [credId, setCredId] = useState(initial?.credentialProfileId ?? "");
  const [gwId, setGwId] = useState(initial?.gatewayProfileId ?? "");
  const [colorTag, setColorTag] = useState<string>(parsedSettings.colorTag ?? "");
  const [tagsInput, setTagsInput] = useState(parsedTags);
  const [notes, setNotes] = useState(initial?.notes ?? "");
  const [krpMode, setKrpMode] = useState<string>(parsedSettings.krp?.connectionMode ?? "auto");
  const [krpPeerId, setKrpPeerId] = useState<string>(parsedSettings.krp?.peerId ?? "");
  const [krpRelayId, setKrpRelayId] = useState<string>(parsedSettings.krp?.relayId ?? "");
  const [krpTargetFps, setKrpTargetFps] = useState<number>(Number(parsedSettings.krp?.targetFps ?? 60));
  const [krpEnableAudio, setKrpEnableAudio] = useState<boolean>(parsedSettings.krp?.enableAudio !== false);
  const [krpPreferYuv444, setKrpPreferYuv444] = useState<boolean>(Boolean(parsedSettings.krp?.preferYuv444));
  const [lanPeers, setLanPeers] = useState<KrpDiscoveredPeer[]>([]);
  const [scanningLan, setScanningLan] = useState(false);
  // P4 完整 RDP 高级体验与设备重定向参数（严格对齐 deskhub_domain::ServerSettings 字段名，并兼容历史键回读）
  const [rdpColorDepth, setRdpColorDepth] = useState<number>(Number(parsedSettings.colorDepth ?? 32));
  const [rdpAudioMode, setRdpAudioMode] = useState<number>(
    Number(parsedSettings.audio ?? parsedSettings.audioRedirectionMode ?? 0)
  );
  const [rdpClipboard, setRdpClipboard] = useState<boolean>(parsedSettings.redirectClipboard !== false);
  const [rdpDrives, setRdpDrives] = useState<boolean>(Boolean(parsedSettings.redirectDrives));
  const [rdpPrinters, setRdpPrinters] = useState<boolean>(Boolean(parsedSettings.redirectPrinters));
  const [rdpSmartCards, setRdpSmartCards] = useState<boolean>(Boolean(parsedSettings.redirectSmartCards));
  const [rdpAudioCap, setRdpAudioCap] = useState<boolean>(
    Boolean(parsedSettings.redirectMicrophone ?? parsedSettings.audioCaptureRedirectionMode)
  );
  const [rdpAdmin, setRdpAdmin] = useState<boolean>(
    Boolean(parsedSettings.connectToAdministerServer ?? parsedSettings.connectToConsole)
  );
  const [rdpBitmapCache, setRdpBitmapCache] = useState<boolean>(Boolean(parsedSettings.bitmapPersistence));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose, !saving);

  const handleScanLanForForm = async () => {
    setScanningLan(true);
    setError(null);
    try {
      const peers = await invoke<KrpDiscoveredPeer[]>("krp_scan_lan", { timeoutMs: 1400 });
      setLanPeers(peers);
      if (peers.length === 0) {
        setError("局域网 UDP 17588 暂未发现广播中的 KuKu 被控端");
      }
    } catch (err) {
      setError(`局域网扫描失败：${String(err)}`);
    } finally {
      setScanningLan(false);
    }
  };

  const applyLanPeer = (peer: KrpDiscoveredPeer) => {
    const parsed = parseHostPort(peer.addr, peer.krpPort || 17582);
    const parsedHost = parsed?.host ?? peer.addr.trim();
    const parsedPort = parsed?.port ?? (peer.krpPort || 17582);
    if (!name.trim()) setName(peer.hostName || parsedHost);
    setHost(parsedHost);
    setPort(String(parsedPort));
    setOsType(peer.platform.toLowerCase().includes("linux") ? "Linux" : "Windows");
    if (krpMode === "self_hosted_relay") setKrpMode("auto");
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const cleanName = name.trim();
    const cleanHost = host.trim() || (protocol === "Krp" ? krpPeerId.trim() : "");
    const parsedPort = Number(port);
    if (!cleanName) {
      setError("请填写服务器显示名称（必填）。");
      return;
    }
    if (!cleanHost) {
      setError(
        protocol === "Krp"
          ? "请填写局域网主机 IP 或 9 位 KuKu 设备码。"
          : "请填写主机地址 / IP（必填）。"
      );
      return;
    }
    if (!Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535) {
      setError("端口必须是 1–65535 之间的整数。");
      return;
    }

    setSaving(true);
    setError(null);
    try {
      const nextSettings: Record<string, unknown> = {
        ...parsedSettings,
        colorTag: colorTag || null,
        colorDepth: rdpColorDepth,
        audio: rdpAudioMode,
        redirectClipboard: rdpClipboard,
        redirectDrives: rdpDrives,
        redirectPrinters: rdpPrinters,
        redirectSmartCards: rdpSmartCards,
        redirectMicrophone: rdpAudioCap,
        connectToAdministerServer: rdpAdmin,
        bitmapPersistence: rdpBitmapCache,
      };
      delete nextSettings.audioRedirectionMode;
      delete nextSettings.audioCaptureRedirectionMode;
      delete nextSettings.connectToConsole;
      if (protocol === "Krp") {
        nextSettings.krp = {
          connectionMode: krpMode,
          peerId: krpPeerId.trim() || null,
          relayId: krpRelayId || null,
          targetFps: krpTargetFps,
          enableAudio: krpEnableAudio,
          preferYuv444: krpPreferYuv444,
        };
      }
      const tagsList = tagsInput
        .split(/[,，\s]+/)
        .map((s) => s.trim())
        .filter(Boolean);
      await invoke("upsert_server", {
        req: {
          id: initial?.id || null,
          groupId: groupId || null,
          name: cleanName,
          host: cleanHost,
          port: parsedPort,
          osType,
          protocol,
          notes: notes.trim() || null,
          tagsJson: tagsList.length > 0 ? JSON.stringify(tagsList) : null,
          credentialProfileId: credId || null,
          gatewayProfileId: gwId || null,
          settingsJson: JSON.stringify(nextSettings),
          sortOrder: initial?.sortOrder ?? 0,
        },
      });
      onSaved();
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <form
        onSubmit={handleSubmit}
        className="w-[600px] max-w-[95vw] max-h-[90vh] overflow-y-auto rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold flex items-center gap-2">
            <Server size={15} className="text-sky-400" />
            {initial?.id ? "编辑服务器" : "新增服务器"}
          </h2>
          <button type="button" onClick={onClose} className="p-1 rounded hover:bg-zinc-800">
            <X size={15} />
          </button>
        </div>

        <div className="grid grid-cols-2 gap-3">
          <label className="space-y-1">
            <span className="text-zinc-400">显示名称 *</span>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
              placeholder="例如：生产 Web-01"
            />
          </label>
          <label className="space-y-1">
            <span className="text-zinc-400">所属分组</span>
            <select
              value={groupId}
              onChange={(e) => setGroupId(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            >
              <option value="">自动放入「未分组」</option>
              {catalog.groups.map((g) => (
                <option key={g.id} value={g.id}>
                  {g.name}
                </option>
              ))}
            </select>
          </label>

          <label className="space-y-1">
            <span className="text-zinc-400">连接协议</span>
            <select
              value={protocol}
              onChange={(e) => {
                const p = e.target.value as ConnectionProtocol;
                setProtocol(p);
                if (p === "Rdp") {
                  setOsType("Windows");
                  setPort("3389");
                } else if (p === "Ssh") {
                  setOsType("Linux");
                  setPort("22");
                } else if (p === "Krp") {
                  setPort("17582");
                }
              }}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            >
              <option value="Auto">Auto（按系统类型自动匹配）</option>
              <option value="Rdp">Windows RDP (FreeRDP 3)</option>
              <option value="Ssh">Linux SSH + SFTP + AI</option>
              <option value="Krp">KuKu Remote (KRP 直连/自建中继)</option>
            </select>
          </label>

          <label className="space-y-1">
            <span className="text-zinc-400">操作系统类型</span>
            <select
              value={osType}
              onChange={(e) => {
                const nextOs = e.target.value as OsType;
                setOsType(nextOs);
                if (protocol === "Auto") {
                  if (nextOs === "Linux" && port.trim() === "3389") setPort("22");
                  else if (nextOs === "Windows" && port.trim() === "22") setPort("3389");
                }
              }}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            >
              <option value="Windows">Windows</option>
              <option value="Linux">Linux</option>
            </select>
          </label>

          <label className="space-y-1">
            <span className="text-zinc-400">主机地址 / IP *</span>
            <input
              value={host}
              onChange={(e) => setHost(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
              placeholder="192.168.1.10"
            />
          </label>
          <label className="space-y-1">
            <span className="text-zinc-400">端口 *</span>
            <input
              value={port}
              onChange={(e) => setPort(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
            />
          </label>

          <label className="space-y-1">
            <span className="text-zinc-400">凭据档案（留空则按分组/全局继承）</span>
            <select
              value={credId}
              onChange={(e) => setCredId(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            >
              <option value="">（继承分组或全局默认）</option>
              {catalog.credentials.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.name} ({c.username})
                </option>
              ))}
            </select>
          </label>

          <label className="space-y-1">
            <span className="text-zinc-400">标签色标</span>
            <select
              value={colorTag}
              onChange={(e) => setColorTag(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            >
              <option value="">无色标</option>
              <option value="red">红色（生产高危）</option>
              <option value="orange">橙色</option>
              <option value="yellow">黄色</option>
              <option value="green">绿色</option>
              <option value="blue">蓝色</option>
              <option value="purple">紫色</option>
            </select>
          </label>
        </div>

        {(protocol === "Rdp" || (protocol === "Auto" && osType === "Windows")) && (
          <details className="rounded-xl bg-zinc-950/80 border border-zinc-800 px-3 py-2">
            <summary className="cursor-pointer text-sky-300 font-medium">
              RDP 高级设置（画质 / 音频 / 设备重定向 / 管理会话）
            </summary>
            <div className="pt-2.5 space-y-2.5">
              <div className="grid grid-cols-2 gap-2">
                <label className="space-y-1">
                  <span className="text-zinc-400">色深</span>
                  <select
                    value={rdpColorDepth}
                    onChange={(e) => setRdpColorDepth(Number(e.target.value))}
                    className="w-full px-2 py-1 rounded bg-zinc-900 border border-zinc-700"
                  >
                    <option value={32}>32 位真彩（推荐）</option>
                    <option value={24}>24 位</option>
                    <option value={16}>16 位（低带宽）</option>
                  </select>
                </label>
                <label className="space-y-1">
                  <span className="text-zinc-400">音频模式</span>
                  <select
                    value={rdpAudioMode}
                    onChange={(e) => setRdpAudioMode(Number(e.target.value))}
                    className="w-full px-2 py-1 rounded bg-zinc-900 border border-zinc-700"
                  >
                    <option value={0}>在本地播放（默认）</option>
                    <option value={1}>保留在远端播放</option>
                    <option value={2}>静音不播放</option>
                  </select>
                </label>
              </div>
              {catalog.gateways.length > 0 && (
                <label className="block space-y-1">
                  <span className="text-zinc-400">RD Gateway (TSG)</span>
                  <select
                    value={gwId}
                    onChange={(e) => setGwId(e.target.value)}
                    className="w-full px-2 py-1 rounded bg-zinc-900 border border-zinc-700"
                  >
                    <option value="">直连（不使用网关）</option>
                    {catalog.gateways.map((g) => (
                      <option key={g.id} value={g.id}>
                        {g.name} ({g.hostname}:{g.port})
                      </option>
                    ))}
                  </select>
                </label>
              )}
              <div className="grid grid-cols-3 gap-1.5 text-[11px] text-zinc-300">
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpClipboard} onChange={(e) => setRdpClipboard(e.target.checked)} />
                  剪贴板 (CLIPRDR)
                </label>
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpDrives} onChange={(e) => setRdpDrives(e.target.checked)} />
                  本地驱动器
                </label>
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpPrinters} onChange={(e) => setRdpPrinters(e.target.checked)} />
                  打印机
                </label>
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpSmartCards} onChange={(e) => setRdpSmartCards(e.target.checked)} />
                  智能卡
                </label>
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpAudioCap} onChange={(e) => setRdpAudioCap(e.target.checked)} />
                  麦克风采集
                </label>
                <label className="flex items-center gap-1.5">
                  <input type="checkbox" checked={rdpAdmin} onChange={(e) => setRdpAdmin(e.target.checked)} />
                  管理会话 (/admin)
                </label>
                <label className="flex items-center gap-1.5 col-span-2">
                  <input type="checkbox" checked={rdpBitmapCache} onChange={(e) => setRdpBitmapCache(e.target.checked)} />
                  持久化位图缓存（红线 #8 默认关闭）
                </label>
              </div>
            </div>
          </details>
        )}

        {protocol === "Krp" && (
          <div className="p-3 rounded-xl bg-violet-950/30 border border-violet-500/30 space-y-2.5">
            <div className="flex items-center justify-between">
              <span className="text-violet-300 font-medium flex items-center gap-1.5">
                <Wifi size={12} /> KuKu Remote (KRP) 连接与画面参数
              </span>
              <button
                type="button"
                disabled={scanningLan}
                onClick={() => void handleScanLanForForm()}
                className="px-2 py-0.5 rounded-md bg-violet-600/80 hover:bg-violet-500 disabled:opacity-50 text-white text-[11px] flex items-center gap-1"
              >
                <Radar size={11} /> {scanningLan ? "扫描中..." : "扫描局域网填入"}
              </button>
            </div>

            {lanPeers.length > 0 && (
              <div className="flex flex-wrap gap-1.5 pt-0.5">
                {lanPeers.map((peer) => (
                  <button
                    key={peer.hostId}
                    type="button"
                    onClick={() => applyLanPeer(peer)}
                    className="px-2 py-1 rounded-lg bg-zinc-950/90 border border-violet-500/40 hover:border-violet-400 text-[11px] font-mono text-zinc-200"
                    title="点击自动填入名称、IP 与端口"
                  >
                    {peer.hostName} ({peer.addr})
                  </button>
                ))}
              </div>
            )}

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <label className="space-y-1">
                <span className="text-violet-300">KRP 连接方式</span>
                <select
                  value={krpMode}
                  onChange={(e) => setKrpMode(e.target.value)}
                  className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                >
                  <option value="auto">自动（直连优先 → 中继兜底）</option>
                  <option value="lan_direct">仅局域网直连</option>
                  <option value="self_hosted_relay">自建中继穿透</option>
                </select>
              </label>
              <label className="space-y-1">
                <span className="text-violet-300">绑定自建中继</span>
                <select
                  value={krpRelayId}
                  onChange={(e) => setKrpRelayId(e.target.value)}
                  className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
                >
                  <option value="">不使用中继</option>
                  {catalog.relays.map((r) => (
                    <option key={r.id} value={r.id}>
                      {r.name}
                    </option>
                  ))}
                </select>
              </label>
              <label className="space-y-1">
                <span className="text-violet-300">9 位设备码（中继穿透时填写）</span>
                <input
                  value={krpPeerId}
                  onChange={(e) => setKrpPeerId(e.target.value)}
                  placeholder="123 456 789"
                  className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                />
              </label>
              <label className="space-y-1">
                <span className="text-violet-300">目标帧率 (FPS)</span>
                <select
                  value={krpTargetFps}
                  onChange={(e) => setKrpTargetFps(Number(e.target.value))}
                  className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
                >
                  {[30, 60, 90, 120, 144].map((fps) => (
                    <option key={fps} value={fps}>
                      {fps} FPS
                    </option>
                  ))}
                </select>
              </label>
            </div>

            <div className="flex flex-wrap items-center gap-5 pt-0.5 text-[11px] text-zinc-300">
              <label className="flex items-center gap-1.5 cursor-pointer">
                <input
                  type="checkbox"
                  checked={krpEnableAudio}
                  onChange={(e) => setKrpEnableAudio(e.target.checked)}
                />
                <span>启用远端音频流</span>
              </label>
              <label className="flex items-center gap-1.5 cursor-pointer">
                <input
                  type="checkbox"
                  checked={krpPreferYuv444}
                  onChange={(e) => setKrpPreferYuv444(e.target.checked)}
                />
                <span>YUV444 文字锐利</span>
              </label>
            </div>
          </div>
        )}

        <div className="grid grid-cols-2 gap-3">
          <label className="block space-y-1">
            <span className="text-zinc-400">标签（逗号分隔，供智能分组与搜索匹配）</span>
            <input
              value={tagsInput}
              onChange={(e) => setTagsInput(e.target.value)}
              placeholder="prod, web, beijing"
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
            />
          </label>
          <label className="block space-y-1">
            <span className="text-zinc-400">备注</span>
            <input
              value={notes}
              onChange={(e) => setNotes(e.target.value)}
              className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
            />
          </label>
        </div>

        {error && (
          <div className="px-3 py-2 rounded-lg bg-rose-950/60 border border-rose-500/40 text-rose-300">
            {error}
          </div>
        )}

        <div className="flex justify-end gap-2 pt-2">
          <button
            type="button"
            onClick={onClose}
            className="px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
          >
            取消
          </button>
          <button
            type="submit"
            disabled={saving}
            className="px-4 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 text-white font-medium"
          >
            {saving ? "保存中..." : "保存"}
          </button>
        </div>
      </form>
    </div>
  );
};

// =========================================================================
// 2. 批量添加服务器弹窗（红线 #30：成功后后端广播 CatalogChanged 立即刷新）
// =========================================================================

export const BatchAddModal: React.FC<{
  catalog: CatalogSnapshot;
  defaultGroupId?: string;
  onClose: () => void;
}> = ({ catalog, defaultGroupId, onClose }) => {
  const [groupId, setGroupId] = useState(defaultGroupId ?? catalog.groups[0]?.id ?? "");
  const [protocol, setProtocol] = useState<ConnectionProtocol>("Rdp");
  const [lines, setLines] = useState("");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose, !saving);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const defaultPort = protocol === "Ssh" ? 22 : protocol === "Krp" ? 17582 : 3389;
    const rawLines = lines
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    if (rawLines.length === 0) {
      setError("请至少输入一行主机地址");
      return;
    }
    const parsed = [];
    for (let idx = 0; idx < rawLines.length; idx++) {
      const parts = rawLines[idx].split(/\s+/);
      const hp = parseHostPort(parts[0], defaultPort);
      if (!hp) {
        setError(`第 ${idx + 1} 行地址或端口格式无效：${parts[0]}`);
        return;
      }
      parsed.push({
        id: null,
        groupId: groupId || null,
        name: parts.slice(1).join(" ") || hp.host,
        host: hp.host,
        port: hp.port,
        osType: protocol === "Ssh" ? "Linux" : "Windows",
        protocol,
        notes: null,
        tagsJson: null,
        credentialProfileId: null,
        gatewayProfileId: null,
        settingsJson: null,
        sortOrder: 0,
      });
    }
    setSaving(true);
    setError(null);
    try {
      await invoke("batch_add_servers", { items: parsed });
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <form
        onSubmit={handleSubmit}
        className="w-[480px] max-w-[95vw] rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">批量添加服务器</h2>
          <button type="button" onClick={onClose}>
            <X size={15} />
          </button>
        </div>
        <div className="grid grid-cols-2 gap-2">
          <select
            value={groupId}
            onChange={(e) => setGroupId(e.target.value)}
            className="px-2 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
          >
            <option value="">自动放入「未分组」</option>
            {catalog.groups.map((g) => (
              <option key={g.id} value={g.id}>
                {g.name}
              </option>
            ))}
          </select>
          <select
            value={protocol}
            onChange={(e) => setProtocol(e.target.value as ConnectionProtocol)}
            className="px-2 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
          >
            <option value="Rdp">Windows RDP (3389)</option>
            <option value="Ssh">Linux SSH (22)</option>
            <option value="Krp">KuKu Remote (17582)</option>
          </select>
        </div>
        <textarea
          rows={7}
          value={lines}
          onChange={(e) => setLines(e.target.value)}
          placeholder={"每行一台，格式：IP[:端口] [显示名称]\n10.0.1.10 Web-01\n10.0.1.11:2222 DB-Master"}
          className="w-full p-2.5 rounded-lg bg-zinc-950 border border-zinc-700 font-mono"
        />
        {error && <div className="text-rose-400">{error}</div>}
        <div className="flex justify-end gap-2">
          <button type="button" onClick={onClose} className="px-3 py-1.5 rounded-lg bg-zinc-800">
            取消
          </button>
          <button
            type="submit"
            disabled={saving}
            className="px-4 py-1.5 rounded-lg bg-sky-600 text-white"
          >
            {saving ? "添加中..." : "批量入库"}
          </button>
        </div>
      </form>
    </div>
  );
};

// =========================================================================
// 3. 分组编辑弹窗
// =========================================================================

export const GroupEditModal: React.FC<{
  catalog: CatalogSnapshot;
  initial?: ServerGroup | null;
  defaultParentId?: string;
  onClose: () => void;
}> = ({ catalog, initial, defaultParentId, onClose }) => {
  const gs = (() => {
    try {
      return initial?.settingsJson ? JSON.parse(initial.settingsJson) : {};
    } catch {
      return {};
    }
  })();
  const [name, setName] = useState(initial?.name ?? "");
  const [parentId, setParentId] = useState(initial?.parentId ?? defaultParentId ?? "");
  const [credId, setCredId] = useState<string>(
    gs.credentialProfileId ?? gs.CredentialProfileId ?? ""
  );
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose, !saving);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setSaving(true);
    setError(null);
    try {
      await invoke("upsert_group", {
        req: {
          id: initial?.id ?? null,
          parentId: parentId || null,
          name: name.trim(),
          sortOrder: initial?.sortOrder ?? 0,
          settingsJson: credId ? JSON.stringify({ credentialProfileId: credId }) : null,
        },
      });
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <form
        onSubmit={handleSubmit}
        className="w-[400px] max-w-[95vw] rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">{initial ? "编辑分组" : "新建分组"}</h2>
          <button type="button" onClick={onClose}>
            <X size={15} />
          </button>
        </div>
        <label className="block space-y-1">
          <span className="text-zinc-400">分组名称 *</span>
          <input
            value={name}
            onChange={(e) => setName(e.target.value)}
            className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
          />
        </label>
        <label className="block space-y-1">
          <span className="text-zinc-400">父分组</span>
          <select
            value={parentId}
            onChange={(e) => setParentId(e.target.value)}
            className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
          >
            <option value="">（根级分组）</option>
            {catalog.groups
              .filter((g) => g.id !== initial?.id)
              .map((g) => (
                <option key={g.id} value={g.id}>
                  {g.name}
                </option>
              ))}
          </select>
        </label>
        <label className="block space-y-1">
          <span className="text-zinc-400">组级继承凭据</span>
          <select
            value={credId}
            onChange={(e) => setCredId(e.target.value)}
            className="w-full px-2.5 py-1.5 rounded-lg bg-zinc-950 border border-zinc-700"
          >
            <option value="">（不设置）</option>
            {catalog.credentials.map((c) => (
              <option key={c.id} value={c.id}>
                {c.name} ({c.username})
              </option>
            ))}
          </select>
        </label>
        {error && <div className="text-rose-400">{error}</div>}
        <div className="flex justify-end gap-2">
          <button type="button" onClick={onClose} className="px-3 py-1.5 rounded-lg bg-zinc-800">
            取消
          </button>
          <button type="submit" disabled={saving} className="px-4 py-1.5 rounded-lg bg-sky-600 text-white">
            {saving ? "保存中..." : "保存"}
          </button>
        </div>
      </form>
    </div>
  );
};

// =========================================================================
// 4. 凭据管理弹窗（密码 + SSH 私钥 + 引用保护红线 #5 + 编辑与清空密码支持）
// =========================================================================

export const CredentialManagerModal: React.FC<{
  catalog: CatalogSnapshot;
  onClose: () => void;
  onNotify: (msg: string) => void;
}> = ({ catalog, onClose, onNotify }) => {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editingHasPassword, setEditingHasPassword] = useState(false);
  const [clearPassword, setClearPassword] = useState(false);
  const [name, setName] = useState("");
  const [username, setUsername] = useState("");
  const [domain, setDomain] = useState("");
  const [authType, setAuthType] = useState<SshAuthType>("Password");
  const [keyPath, setKeyPath] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose);

  const resetForm = () => {
    setEditingId(null);
    setEditingHasPassword(false);
    setClearPassword(false);
    setName("");
    setUsername("");
    setDomain("");
    setAuthType("Password");
    setKeyPath("");
    setPassword("");
    setError(null);
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    if (!name.trim() || !username.trim()) {
      setError("请填写档案名称和用户名");
      return;
    }
    if (authType === "PrivateKey" && !keyPath.trim()) {
      setError("私钥认证模式必须填写或选择 SSH 私钥文件路径");
      return;
    }
    try {
      await invoke("upsert_credential", {
        req: {
          id: editingId,
          name: name.trim(),
          username: username.trim(),
          domain: domain.trim() || null,
          authType,
          keyPath: authType === "PrivateKey" ? keyPath.trim() : null,
          password: password || null,
          clearPassword: Boolean(editingId && clearPassword && !password),
        },
      });
      const wasEdit = Boolean(editingId);
      resetForm();
      onNotify(wasEdit ? "凭据档案已更新" : "凭据档案已加密保存");
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[640px] max-w-[95vw] max-h-[85vh] flex flex-col rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-4 text-xs text-zinc-200">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold flex items-center gap-2">
            <KeyRound size={15} className="text-amber-400" /> 凭据档案库（AES-256-GCM 加密）
          </h2>
          <button onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 space-y-2">
          {editingId && (
            <div className="flex items-center justify-between text-[11px] text-amber-300 bg-amber-950/40 border border-amber-500/30 rounded px-2 py-1">
              <span>正在编辑现有凭据档案（留空密码即保留原有加密密码）</span>
              <button
                type="button"
                onClick={resetForm}
                className="underline hover:text-amber-200"
              >
                取消编辑
              </button>
            </div>
          )}
          <div className="grid grid-cols-3 gap-2">
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="档案名称 *"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={username}
              onChange={(e) => setUsername(e.target.value)}
              placeholder="用户名 *"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={domain}
              onChange={(e) => setDomain(e.target.value)}
              placeholder="域 (可选)"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
          </div>
          <div className="grid grid-cols-[140px_1fr_auto] gap-2">
            <select
              value={authType}
              onChange={(e) => setAuthType(e.target.value as SshAuthType)}
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            >
              <option value="Password">密码认证</option>
              <option value="PrivateKey">SSH 私钥认证</option>
            </select>
            <input
              type="password"
              value={password}
              onChange={(e) => {
                setPassword(e.target.value);
                if (e.target.value) setClearPassword(false);
              }}
              placeholder={
                editingId
                  ? authType === "PrivateKey"
                    ? "新私钥口令 (留空保留原口令)"
                    : "新密码 (留空保留原密码)"
                  : authType === "PrivateKey"
                  ? "私钥口令 (可选)"
                  : "登录密码 (加密存储)"
              }
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <button
              type="submit"
              className="px-3 py-1.5 rounded bg-sky-600 hover:bg-sky-500 text-white font-medium flex items-center justify-center gap-1"
            >
              {editingId ? (
                "保存修改"
              ) : (
                <>
                  <Plus size={13} /> 新增凭据
                </>
              )}
            </button>
          </div>
          {editingId && editingHasPassword && !password && (
            <label className="flex items-center gap-1.5 text-[11px] text-zinc-400 cursor-pointer">
              <input
                type="checkbox"
                checked={clearPassword}
                onChange={(e) => setClearPassword(e.target.checked)}
              />
              <span>清除此凭据已保存的密码/口令（改为空密码或每次交互输入）</span>
            </label>
          )}
          {authType === "PrivateKey" && (
            <div className="flex gap-2">
              <input
                value={keyPath}
                onChange={(e) => setKeyPath(e.target.value)}
                placeholder="SSH 私钥路径（如 C:\Users\...\id_ed25519）"
                className="flex-1 px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700 font-mono"
              />
              <button
                type="button"
                onClick={async () => {
                  const p = await invoke<string | null>("pick_open_file", {
                    title: "选择 SSH 私钥文件（支持无后缀 id_ed25519 / id_rsa）",
                    extensions: [],
                  });
                  if (p) setKeyPath(p);
                }}
                className="px-2.5 py-1 rounded bg-zinc-800 hover:bg-zinc-700"
              >
                浏览...
              </button>
            </div>
          )}
          {error && <div className="text-rose-400">{error}</div>}
        </form>

        <div className="flex-1 overflow-y-auto divide-y divide-zinc-800 border border-zinc-800 rounded-xl">
          {catalog.credentials.map((c) => (
            <div
              key={c.id}
              className={`flex items-center justify-between px-3 py-2 ${
                editingId === c.id ? "bg-amber-950/20" : ""
              }`}
            >
              <div className="min-w-0">
                <div className="font-medium text-zinc-100 truncate">{c.name}</div>
                <div className="text-[11px] font-mono text-zinc-400 truncate">
                  {c.domain ? `${c.domain}\\` : ""}
                  {c.username} · {c.authType} {c.hasPassword ? "· 已加密存密" : "· 无密码"}
                  {c.keyPath ? ` · ${c.keyPath}` : ""}
                </div>
              </div>
              <div className="flex items-center gap-1 shrink-0">
                <button
                  onClick={() => {
                    setEditingId(c.id);
                    setEditingHasPassword(c.hasPassword);
                    setClearPassword(false);
                    setName(c.name);
                    setUsername(c.username);
                    setDomain(c.domain ?? "");
                    setAuthType(c.authType);
                    setKeyPath(c.keyPath ?? "");
                    setPassword("");
                    setError(null);
                  }}
                  className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-sky-400"
                  title="编辑凭据"
                >
                  <Pencil size={13} />
                </button>
                <button
                  onClick={async () => {
                    try {
                      await invoke("delete_credential", { credentialId: c.id });
                      if (editingId === c.id) resetForm();
                    } catch (err) {
                      setError(String(err));
                    }
                  }}
                  className="p-1.5 rounded hover:bg-rose-950 text-zinc-400 hover:text-rose-400"
                  title="删除凭据（受引用保护检查）"
                >
                  <Trash2 size={13} />
                </button>
              </div>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 5. 自建 KuKu 中继节点管理弹窗（含 kuku-relay://v1|enc1 分享码导入导出与测速）
// =========================================================================

export const RelayManagerModal: React.FC<{
  catalog: CatalogSnapshot;
  onClose: () => void;
  onNotify: (msg: string) => void;
}> = ({ catalog, onClose, onNotify }) => {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [wsUrl, setWsUrl] = useState("");
  const [accessKey, setAccessKey] = useState("");
  const [pubkeyHex, setPubkeyHex] = useState("");
  const [connectionMode, setConnectionMode] = useState<"auto" | "relay_only">("auto");
  const [shareCode, setShareCode] = useState("");
  const [sharePass, setSharePass] = useState("");
  const [exportPass, setExportPass] = useState("");
  const [probeMsg, setProbeMsg] = useState<string | null>(null);
  const [lastProbe, setLastProbe] = useState<KrpRelayProbeView | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose);

  const resetForm = () => {
    setEditingId(null);
    setName("");
    setWsUrl("");
    setAccessKey("");
    setPubkeyHex("");
    setConnectionMode("auto");
    setLastProbe(null);
    setProbeMsg(null);
    setError(null);
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    try {
      await invoke("upsert_self_hosted_relay", {
        req: {
          id: editingId,
          name: name.trim(),
          wsUrl: wsUrl.trim(),
          serverPubkeyHex: pubkeyHex.trim() || null,
          connectionMode,
          accessKey: accessKey.trim() || null,
        },
      });
      const wasEdit = Boolean(editingId);
      resetForm();
      onNotify(
        wasEdit
          ? "自建 kuku-relay 中继节点已更新"
          : "自建 kuku-relay 中继节点已保存（Access Key 已加密）"
      );
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[680px] max-w-[95vw] max-h-[86vh] flex flex-col rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold flex items-center gap-2 text-violet-300">
            <Wifi size={15} /> KuKu 自建中继节点（纯自建，彻底禁用官方云）
          </h2>
          <button onClick={onClose} className="p-1 rounded hover:bg-zinc-800">
            <X size={15} />
          </button>
        </div>

        {/* 分享码一键导入 */}
        <div className="p-3 rounded-xl bg-violet-950/25 border border-violet-500/30 space-y-2">
          <div className="text-[11px] text-violet-200 font-medium">
            通过分享码导入（支持 kuku-relay://v1/... 与加密 kuku-relay://enc1/...）
          </div>
          <div className="flex gap-2">
            <input
              value={shareCode}
              onChange={(e) => setShareCode(e.target.value)}
              placeholder="粘贴 kuku-relay://..."
              className="flex-1 px-2 py-1.5 rounded bg-zinc-950 border border-zinc-700 font-mono"
            />
            <input
              type="password"
              value={sharePass}
              onChange={(e) => setSharePass(e.target.value)}
              placeholder="口令 (enc1 必填)"
              className="w-32 px-2 py-1.5 rounded bg-zinc-950 border border-zinc-700"
            />
            <button
              onClick={async () => {
                setError(null);
                try {
                  const ids = await invoke<string[]>("krp_import_relay_share_code", {
                    code: shareCode.trim(),
                    passphrase: sharePass || null,
                  });
                  setShareCode("");
                  onNotify(`已导入 ${ids.length} 个自建中继节点`);
                } catch (err) {
                  setError(String(err));
                }
              }}
              className="px-3 py-1.5 rounded bg-violet-600 hover:bg-violet-500 text-white"
            >
              导入
            </button>
          </div>
        </div>

        {/* 手动新增/编辑与测速 */}
        <form onSubmit={handleSave} className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 space-y-2">
          {editingId && (
            <div className="flex items-center justify-between text-[11px] text-violet-300 bg-violet-950/40 border border-violet-500/30 rounded px-2 py-1">
              <span>正在编辑现有中继节点（Access Key 留空即保留原有密钥）</span>
              <button type="button" onClick={resetForm} className="underline hover:text-violet-200">
                取消编辑
              </button>
            </div>
          )}
          <div className="grid grid-cols-2 gap-2">
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="节点名称（如：阿里云自建中继）"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={wsUrl}
              onChange={(e) => setWsUrl(e.target.value)}
              placeholder="wss://relay.yourdomain.com:17582/ws"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700 font-mono"
            />
            <input
              type="password"
              value={accessKey}
              onChange={(e) => setAccessKey(e.target.value)}
              placeholder={
                editingId
                  ? "新 Access Key（留空保留现有密钥）"
                  : "Access Key (存入 Vault 加密槽)"
              }
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <select
              value={connectionMode}
              onChange={(e) => setConnectionMode(e.target.value as "auto" | "relay_only")}
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            >
              <option value="auto">传输策略：P2P 打洞优先（推荐）</option>
              <option value="relay_only">传输策略：强制中继转发（严格 NAT）</option>
            </select>
          </div>
          <div className="flex gap-2">
            <input
              value={pubkeyHex}
              onChange={(e) => setPubkeyHex(e.target.value)}
              placeholder="服务端 Ed25519 公钥钉扎 Hex (可选，探测后可一键填入)"
              className="flex-1 px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700 font-mono"
            />
            {lastProbe?.serverPubkeyHex && lastProbe.serverPubkeyHex !== pubkeyHex.trim() && (
              <button
                type="button"
                onClick={() => {
                  if (lastProbe.serverPubkeyHex) {
                    setPubkeyHex(lastProbe.serverPubkeyHex);
                    onNotify("已自动填入探测到的中继 Ed25519 公钥");
                  }
                }}
                className="px-2.5 py-1 rounded bg-emerald-600/20 border border-emerald-500/40 text-emerald-300 hover:bg-emerald-600/30 flex items-center gap-1 shrink-0"
              >
                <ShieldCheck size={12} /> 一键填入公钥钉扎
              </button>
            )}
          </div>
          <div className="flex items-center justify-between gap-2">
            <button
              type="button"
              onClick={async () => {
                setProbeMsg("探测中...");
                setLastProbe(null);
                try {
                  const res = await invoke<KrpRelayProbeView>("krp_probe_relay", {
                    wsUrl: wsUrl.trim(),
                    accessKey: accessKey.trim() || null,
                    pubkeyHex: pubkeyHex.trim() || null,
                  });
                  setLastProbe(res);
                  setProbeMsg(
                    res.reachable
                      ? `可达 · RTT ${res.rttMs ?? 0}ms · 版本 ${res.serverVersion ?? "-"}${
                          res.pubkeyVerified ? " · 公钥已校验" : ""
                        }`
                      : "不可达"
                  );
                } catch (err) {
                  setProbeMsg(`探测失败：${String(err)}`);
                }
              }}
              className="px-2.5 py-1 rounded bg-zinc-800 hover:bg-zinc-700 shrink-0"
            >
              测试节点连通性
            </button>
            <div className="flex items-center gap-2 min-w-0">
              {probeMsg && <span className="text-sky-300 truncate">{probeMsg}</span>}
              <button type="submit" className="px-3 py-1.5 rounded ku-primary-btn font-medium shrink-0">
                {editingId ? "保存修改" : "保存节点"}
              </button>
            </div>
          </div>
          {error && <div className="text-rose-400">{error}</div>}
        </form>

        {/* 导出分享码可选加密口令 */}
        <div className="flex items-center justify-between gap-2 px-1">
          <span className="text-[11px] text-zinc-400">
            已保存 {catalog.relays.length} 个节点（点击右侧按钮复制分享码）
          </span>
          <input
            type="password"
            value={exportPass}
            onChange={(e) => setExportPass(e.target.value)}
            placeholder="导出加密口令（留空导 v1，填写导 enc1）"
            className="w-60 px-2 py-1 rounded bg-zinc-950 border border-zinc-700 text-[11px]"
          />
        </div>

        <div className="flex-1 overflow-y-auto divide-y divide-zinc-800 border border-zinc-800 rounded-xl">
          {catalog.relays.length === 0 ? (
            <div className="p-6 text-center text-zinc-500">
              暂未配置自建中继节点（纯局域网直连无需中继，跨网穿透请添加自建 kuku-relay）
            </div>
          ) : (
            catalog.relays.map((r) => (
              <div
                key={r.id}
                className={`flex items-center justify-between gap-2 px-3 py-2 ${
                  editingId === r.id ? "bg-violet-950/20" : ""
                }`}
              >
                <div className="min-w-0">
                  <div className="flex items-center gap-1.5">
                    <span className="font-medium text-zinc-100 truncate">{r.name}</span>
                    <span className="px-1.5 py-0.5 rounded bg-zinc-800 text-[10px] text-zinc-300">
                      {r.connectionMode === "relay_only" ? "强制中继" : "P2P优先"}
                    </span>
                    {r.serverPubkeyHex && (
                      <span className="px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-400 text-[10px]">
                        公钥钉扎
                      </span>
                    )}
                  </div>
                  <div className="text-[11px] font-mono text-zinc-400 truncate">
                    {r.wsUrl} · {r.hasAccessKey ? "已加密 Key" : "无 Key"}
                  </div>
                </div>
                <div className="flex items-center gap-1.5 shrink-0">
                  <button
                    onClick={async () => {
                      setError(null);
                      try {
                        const pass = exportPass.trim() || null;
                        const code = await invoke<string>("krp_export_relay_share_code", {
                          relayIds: [r.id],
                          passphrase: pass,
                        });
                        await invoke("write_clipboard", { text: code });
                        onNotify(
                          pass
                            ? "已复制加密 kuku-relay://enc1 分享码到剪贴板"
                            : "已复制 kuku-relay://v1 分享码到剪贴板"
                        );
                      } catch (err) {
                        setError(`导出分享码失败：${String(err)}`);
                      }
                    }}
                    className="px-2 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-[11px]"
                  >
                    {exportPass.trim() ? "加密导出" : "复制分享码"}
                  </button>
                  <button
                    onClick={() => {
                      setEditingId(r.id);
                      setName(r.name);
                      setWsUrl(r.wsUrl);
                      setPubkeyHex(r.serverPubkeyHex ?? "");
                      setConnectionMode(r.connectionMode === "relay_only" ? "relay_only" : "auto");
                      setAccessKey("");
                      setProbeMsg(null);
                      setLastProbe(null);
                      setError(null);
                    }}
                    className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-sky-400"
                    title="编辑中继节点"
                  >
                    <Pencil size={13} />
                  </button>
                  <button
                    onClick={() =>
                      void invoke("delete_self_hosted_relay", { relayId: r.id })
                        .then(() => {
                          if (editingId === r.id) resetForm();
                        })
                        .catch((err) => setError(`删除中继失败：${String(err)}`))
                    }
                    className="p-1.5 rounded hover:bg-rose-950 text-rose-400"
                    title="删除中继节点"
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 6. 关闭窗口确认弹窗（红线 #27 / #31）
// =========================================================================

export const CloseConfirmModal: React.FC<{
  onClose: () => void;
  onUpdated?: () => void;
}> = ({ onClose, onUpdated }) => {
  const [remember, setRemember] = useState(false);
  useEscapeClose(onClose);

  const choose = async (action: "tray" | "exit") => {
    try {
      await invoke("confirm_app_close", { action, remember });
      if (remember) onUpdated?.();
    } catch {}
    onClose();
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[380px] rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-4 text-xs text-zinc-200">
        <h2 className="text-sm font-semibold">关闭 DeskHub 主窗口</h2>
        <p className="text-zinc-400">
          你可以隐藏到系统托盘以保持当前远程会话不断开，或断开所有连接直接退出程序。
        </p>
        <label className="flex items-center gap-2 text-zinc-300 cursor-pointer">
          <input
            type="checkbox"
            checked={remember}
            onChange={(e) => setRemember(e.target.checked)}
          />
          <span>记住我的选择（后续可在「设置 → 常规」修改）</span>
        </label>
        <div className="flex justify-end gap-2">
          <button onClick={onClose} className="px-3 py-1.5 rounded-lg bg-zinc-800">
            取消
          </button>
          <button
            onClick={() => void choose("tray")}
            className="px-3 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white"
          >
            隐藏到托盘
          </button>
          <button
            onClick={() => void choose("exit")}
            className="px-3 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 text-white"
          >
            直接退出
          </button>
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 7. SSH 主机密钥确认弹窗（红线 #15） & 高危命令二次确认弹窗（红线 #16） & KRP 动态安全码弹窗
// =========================================================================

export const HostKeyPromptModal: React.FC<{
  prompt: {
    promptId: string;
    info: { host: string; port: number; keyType: string; fingerprintSha256: string };
    isChanged: boolean;
    previousFingerprint?: string | null;
  };
  onResolve: (accept: boolean) => void;
}> = ({ prompt, onResolve }) => (
  <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/75 backdrop-blur-sm">
    <div className="w-[460px] max-w-[95vw] rounded-2xl border border-zinc-700 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
      <div
        className={`flex items-center gap-2 font-semibold text-sm ${
          prompt.isChanged ? "text-rose-400" : "text-amber-300"
        }`}
      >
        <AlertTriangle size={18} />
        {prompt.isChanged ? "严重警告：SSH 主机指纹已变更！" : "首次连接 SSH 主机指纹确认"}
      </div>
      <p className="text-zinc-400">
        {prompt.isChanged
          ? "该主机的公钥与本地已记录指纹不一致，可能存在中间人攻击（MITM）或服务器重装。请务必人工核实后再决定是否放行！"
          : "请核对以下服务器公钥指纹，确认无误后将写入本地 KnownHosts："}
      </p>
      <div className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 font-mono space-y-1 break-all">
        <div>
          目标：{prompt.info.host}:{prompt.info.port} ({prompt.info.keyType})
        </div>
        <div className="text-emerald-400">当前指纹：{prompt.info.fingerprintSha256}</div>
        {prompt.previousFingerprint && (
          <div className="text-rose-400">历史指纹：{prompt.previousFingerprint}</div>
        )}
      </div>
      <div className="flex justify-end gap-2">
        <button
          onClick={() => onResolve(false)}
          className="px-3.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
        >
          拒绝连接
        </button>
        <button
          onClick={() => onResolve(true)}
          className={`px-3.5 py-1.5 rounded-lg text-white ${
            prompt.isChanged ? "bg-rose-600 hover:bg-rose-500" : "bg-sky-600 hover:bg-sky-500"
          }`}
        >
          信任并连接
        </button>
      </div>
    </div>
  </div>
);

export const DangerCommandModal: React.FC<{
  prompt: {
    sessionId: string;
    command: string;
    ruleName: string;
    description: string;
    critical: boolean;
    isMultiline?: boolean;
    fullInput?: string;
  };
  onResolve: (proceed: boolean) => void;
}> = ({ prompt, onResolve }) => (
  <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/75 backdrop-blur-sm">
    <div className="w-[480px] max-w-[95vw] rounded-2xl border border-rose-500/60 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2 text-rose-400 font-semibold text-sm">
          <ShieldAlert size={18} /> 高危命令已被拦截：{prompt.ruleName}
        </div>
        {prompt.isMultiline && (
          <span className="px-1.5 py-0.5 rounded bg-amber-500/20 text-amber-300 text-[10px] shrink-0">
            多行粘贴块
          </span>
        )}
      </div>
      <p className="text-zinc-300">{prompt.description}</p>
      <div className="space-y-1">
        <div className="text-[11px] text-zinc-400">命中危险行：</div>
        <div className="p-2.5 rounded-lg bg-zinc-950 border border-rose-500/40 font-mono text-rose-300 break-all">
          {prompt.command}
        </div>
      </div>
      {prompt.isMultiline && prompt.fullInput && (
        <div className="space-y-1">
          <div className="text-[11px] text-amber-300">
            若点击放行，将发送以下完整粘贴内容：
          </div>
          <pre className="p-2.5 rounded-lg bg-zinc-950 border border-zinc-800 font-mono text-[11px] text-zinc-300 max-h-36 overflow-auto whitespace-pre-wrap break-all">
            {prompt.fullInput}
          </pre>
        </div>
      )}
      <div className="flex justify-end gap-2">
        <button
          onClick={() => onResolve(false)}
          className="px-4 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700"
        >
          取消执行（推荐）
        </button>
        <button
          onClick={() => onResolve(true)}
          className="px-4 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 text-white"
        >
          我已知晓风险，放行执行
        </button>
      </div>
    </div>
  </div>
);

export const KrpDynamicAuthModal: React.FC<{
  notice: KrpAuthPendingEvent;
  onClose: () => void;
}> = ({ notice, onClose }) => {
  const [code, setCode] = useState("");
  const [trust, setTrust] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await invoke("krp_submit_dynamic_auth", {
        attemptId: notice.attemptId,
        hostId: notice.hostId,
        code: code.trim(),
        trustDevice: trust,
      });
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/75 backdrop-blur-sm">
      <form
        onSubmit={submit}
        className="w-[400px] rounded-2xl border border-violet-500/50 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200"
      >
        <h2 className="text-sm font-semibold text-violet-300">
          KuKu Remote 动态安全码认证 — {notice.hostName}
        </h2>
        <p className="text-zinc-400">
          远端正在等待确认，请输入被控端显示的 5 分钟动态安全码或连接密码（不断连即时提交）：
        </p>
        <input
          autoFocus
          value={code}
          onChange={(e) => setCode(e.target.value)}
          placeholder="输入安全码或永久密码..."
          className="w-full px-3 py-2 rounded-lg bg-zinc-950 border border-zinc-700 font-mono text-sm"
        />
        <label className="flex items-center gap-2 text-zinc-400">
          <input type="checkbox" checked={trust} onChange={(e) => setTrust(e.target.checked)} />
          <span>将本机记为远端受信任主控设备</span>
        </label>
        {error && <div className="text-rose-400">{error}</div>}
        <div className="flex justify-end gap-2">
          <button
            type="button"
            onClick={() => {
              void invoke("krp_cancel_dynamic_auth", {
                attemptId: notice.attemptId,
                hostId: notice.hostId,
              }).catch(() => {});
              onClose();
            }}
            className="px-3 py-1.5 rounded-lg bg-zinc-800"
          >
            取消连接
          </button>
          <button
            type="submit"
            disabled={busy}
            className="px-4 py-1.5 rounded-lg bg-violet-600 hover:bg-violet-500 text-white"
          >
            {busy ? "验证中..." : "提交安全码"}
          </button>
        </div>
      </form>
    </div>
  );
};

export const KrpHostKeyChangedModal: React.FC<{
  notice: KrpHostKeyChangedNotice;
  busy?: boolean;
  onRetrust: () => void;
  onCancel: () => void;
}> = ({ notice, busy = false, onRetrust, onCancel }) => (
  <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/75 backdrop-blur-sm">
    <div className="w-[480px] max-w-[95vw] rounded-2xl border border-rose-500/60 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
      <div className="flex items-center gap-2 text-rose-400 font-semibold text-sm">
        <AlertTriangle size={18} /> 警告：KuKu 被控端 Ed25519 主机指纹已变更！
      </div>
      <p className="text-zinc-400 leading-relaxed">
        远端设备 <span className="font-mono text-zinc-200">{notice.hostId}</span> 的公钥指纹与本机此前钉扎的记录不一致。
        这通常发生在被控端重装系统/重建密钥，但也可能意味着中间人攻击（MITM）。请在确认设备归属无误后再决定是否解除旧钉扎。
      </p>
      <div className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 font-mono text-[11px] space-y-1.5 break-all">
        <div className="text-zinc-400">
          设备 ID：<span className="text-zinc-200">{notice.hostId}</span>
        </div>
        <div className="text-rose-400">历史钉扎：{notice.oldFingerprint}</div>
        <div className="text-emerald-400">当前指纹：{notice.newFingerprint}</div>
      </div>
      <div className="flex justify-end gap-2 pt-1">
        <button
          type="button"
          disabled={busy}
          onClick={onCancel}
          className="px-3.5 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 disabled:opacity-50"
        >
          拒绝连接（安全）
        </button>
        <button
          type="button"
          disabled={busy}
          onClick={onRetrust}
          className="px-4 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 disabled:opacity-50 text-white font-medium"
        >
          {busy ? "正在解除旧钉扎..." : "解除旧钉扎并重新信任重连"}
        </button>
      </div>
    </div>
  </div>
);

// =========================================================================
// 8. Ctrl+K 快速跳转面板
// =========================================================================

export const QuickJumpModal: React.FC<{
  servers: ServerItem[];
  onSelect: (srv: ServerItem) => void;
  onClose: () => void;
}> = ({ servers, onSelect, onClose }) => {
  const [q, setQ] = useState("");
  const list = servers
    .filter((s) => {
      const k = q.trim().toLowerCase();
      return !k || s.name.toLowerCase().includes(k) || s.host.toLowerCase().includes(k);
    })
    .slice(0, 12);

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center pt-24 bg-black/60 backdrop-blur-xs"
      onClick={onClose}
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-[500px] max-w-[94vw] rounded-2xl border border-zinc-700 bg-zinc-900 shadow-2xl overflow-hidden text-xs"
      >
        <div className="flex items-center gap-2 px-3.5 py-2.5 border-b border-zinc-800">
          <Search size={15} className="text-sky-400" />
          <input
            autoFocus
            value={q}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") onClose();
              if (e.key === "Enter" && list[0]) {
                onSelect(list[0]);
                onClose();
              }
            }}
            placeholder="输入服务器名称或 IP 快速连接 (Enter 打开，Esc 关闭)..."
            className="flex-1 bg-transparent text-sm text-zinc-100 outline-none"
          />
        </div>
        <div className="max-h-80 overflow-y-auto divide-y divide-zinc-800/60">
          {list.map((s) => (
            <button
              key={s.id}
              onClick={() => {
                onSelect(s);
                onClose();
              }}
              className="w-full px-3.5 py-2 flex items-center justify-between hover:bg-zinc-800 text-left"
            >
              <div>
                <div className="font-medium text-zinc-100">{s.name}</div>
                <div className="font-mono text-[11px] text-zinc-400">
                  {s.host}:{s.port}
                </div>
              </div>
              <span className="px-2 py-0.5 rounded bg-zinc-800 text-zinc-300 uppercase text-[10px]">
                {effectiveProtocol(s)}
              </span>
            </button>
          ))}
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 9. RD Gateway (TSG) 网关管理弹窗（红线 #5：删除网关时自动将绑定服务器回落直连）
// =========================================================================

export const GatewayManagerModal: React.FC<{
  catalog: CatalogSnapshot;
  onClose: () => void;
  onNotify: (msg: string) => void;
}> = ({ catalog, onClose, onNotify }) => {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [hostname, setHostname] = useState("");
  const [port, setPort] = useState("443");
  const [credId, setCredId] = useState("");
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose);

  const resetForm = () => {
    setEditingId(null);
    setName("");
    setHostname("");
    setPort("443");
    setCredId("");
    setError(null);
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim() || !hostname.trim()) {
      setError("请填写网关名称与主机地址");
      return;
    }
    const parsedPort = Number(port.trim());
    if (!Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535) {
      setError("网关端口必须是 1–65535 之间的整数");
      return;
    }
    setError(null);
    try {
      await invoke("upsert_gateway", {
        gateway: {
          id: editingId ?? crypto.randomUUID(),
          name: name.trim(),
          hostname: hostname.trim(),
          port: parsedPort,
          credentialProfileId: credId || null,
          settingsJson: null,
        },
      });
      const wasEdit = Boolean(editingId);
      resetForm();
      onNotify(wasEdit ? "RD Gateway 网关档案已更新" : "RD Gateway 网关档案已保存");
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[560px] max-w-[95vw] max-h-[82vh] flex flex-col rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">RD Gateway (TSG) 网关管理</h2>
          <button onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        <form onSubmit={handleSave} className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 space-y-2">
          {editingId && (
            <div className="flex items-center justify-between text-[11px] text-sky-300 bg-sky-950/40 border border-sky-500/30 rounded px-2 py-1">
              <span>正在编辑 RD Gateway 网关档案</span>
              <button type="button" onClick={resetForm} className="underline hover:text-sky-200">
                取消编辑
              </button>
            </div>
          )}
          <div className="grid grid-cols-[1fr_1.4fr_96px] gap-2">
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="网关名称 *"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={hostname}
              onChange={(e) => setHostname(e.target.value)}
              placeholder="网关地址 rdg.corp.com *"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700 font-mono"
            />
            <input
              value={port}
              onChange={(e) => setPort(e.target.value)}
              placeholder="端口 (443)"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700 font-mono"
            />
          </div>
          <div className="flex gap-2">
            <select
              value={credId}
              onChange={(e) => setCredId(e.target.value)}
              className="flex-1 px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            >
              <option value="">（复用服务器凭据）</option>
              {catalog.credentials.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.name} ({c.username})
                </option>
              ))}
            </select>
            <button type="submit" className="px-3 py-1.5 rounded bg-sky-600 hover:bg-sky-500 text-white">
              {editingId ? "保存修改" : "新增网关"}
            </button>
          </div>
          {error && <div className="text-rose-400">{error}</div>}
        </form>

        <div className="flex-1 overflow-y-auto divide-y divide-zinc-800 border border-zinc-800 rounded-xl">
          {catalog.gateways.length === 0 ? (
            <div className="p-6 text-center text-zinc-500">暂无 RD Gateway 网关配置</div>
          ) : (
            catalog.gateways.map((g) => (
              <div
                key={g.id}
                className={`flex items-center justify-between px-3 py-2 ${
                  editingId === g.id ? "bg-sky-950/20" : ""
                }`}
              >
                <div>
                  <div className="font-medium text-zinc-100">{g.name}</div>
                  <div className="text-[11px] font-mono text-zinc-400">
                    {g.hostname}:{g.port}
                  </div>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <button
                    onClick={() => {
                      setEditingId(g.id);
                      setName(g.name);
                      setHostname(g.hostname);
                      setPort(String(g.port));
                      setCredId(g.credentialProfileId ?? "");
                      setError(null);
                    }}
                    className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-sky-400"
                    title="编辑网关"
                  >
                    <Pencil size={13} />
                  </button>
                  <button
                    onClick={() =>
                      void invoke("delete_gateway", { gatewayId: g.id })
                        .then(() => {
                          if (editingId === g.id) resetForm();
                          onNotify(`已删除网关「${g.name}」，关联服务器已安全回落直连`);
                        })
                        .catch((err) => setError(String(err)))
                    }
                    className="p-1.5 rounded hover:bg-rose-950 text-rose-400"
                    title="删除网关（引用它的服务器将安全回落直连）"
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 10. 智能分组管理弹窗（按名称/主机/标签/协议/收藏动态匹配，支持新增与编辑）
// =========================================================================

export const SmartGroupManagerModal: React.FC<{
  catalog: CatalogSnapshot;
  onClose: () => void;
  onNotify: (msg: string) => void;
}> = ({ catalog, onClose, onNotify }) => {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editingSortOrder, setEditingSortOrder] = useState<number | null>(null);
  const [name, setName] = useState("");
  const [keyword, setKeyword] = useState("");
  const [tag, setTag] = useState("");
  const [osFilter, setOsFilter] = useState("");
  const [protoFilter, setProtoFilter] = useState("");
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose);

  const resetForm = () => {
    setEditingId(null);
    setEditingSortOrder(null);
    setName("");
    setKeyword("");
    setTag("");
    setOsFilter("");
    setProtoFilter("");
    setError(null);
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim()) {
      setError("请填写智能分组名称");
      return;
    }
    const rules: Array<{ kind: string; op: string; value: string }> = [];
    if (keyword.trim()) rules.push({ kind: "nameOrHost", op: "contains", value: keyword.trim() });
    for (const t of tag.split(/[,，]+/).map((s) => s.trim()).filter(Boolean)) {
      rules.push({ kind: "tag", op: "contains", value: t });
    }
    if (osFilter) rules.push({ kind: "os", op: "equals", value: osFilter });
    if (protoFilter) rules.push({ kind: "protocol", op: "equals", value: protoFilter });
    if (rules.length === 0) {
      setError("请至少填写一项匹配条件（关键词、标签、系统或协议）");
      return;
    }
    setError(null);
    const ruleSet = { v: 1, match: "all", rules };
    try {
      await invoke("upsert_smart_group", {
        smartGroup: {
          id: editingId ?? crypto.randomUUID(),
          name: name.trim(),
          ruleJson: JSON.stringify(ruleSet),
          sortOrder: editingSortOrder ?? catalog.smartGroups.length,
        },
      });
      const wasEdit = Boolean(editingId);
      resetForm();
      onNotify(wasEdit ? "智能分组规则已更新" : "智能分组规则已保存");
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[560px] max-w-[95vw] max-h-[82vh] flex flex-col rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">智能分组规则管理</h2>
          <button onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        <form onSubmit={handleSave} className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 space-y-2">
          {editingId && (
            <div className="flex items-center justify-between text-[11px] text-emerald-300 bg-emerald-950/40 border border-emerald-500/30 rounded px-2 py-1">
              <span>正在编辑智能分组规则</span>
              <button type="button" onClick={resetForm} className="underline hover:text-emerald-200">
                取消编辑
              </button>
            </div>
          )}
          <div className="grid grid-cols-2 gap-2">
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="智能分组名称 *"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={keyword}
              onChange={(e) => setKeyword(e.target.value)}
              placeholder="名称或 IP 包含关键词 (可选)"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <input
              value={tag}
              onChange={(e) => setTag(e.target.value)}
              placeholder="匹配标签，逗号分隔 (如 prod,db)"
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            />
            <select
              value={osFilter}
              onChange={(e) => setOsFilter(e.target.value)}
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            >
              <option value="">不限系统类型</option>
              <option value="Windows">仅 Windows</option>
              <option value="Linux">仅 Linux</option>
            </select>
          </div>
          <div className="flex items-center justify-between gap-2">
            <select
              value={protoFilter}
              onChange={(e) => setProtoFilter(e.target.value)}
              className="px-2 py-1.5 rounded bg-zinc-900 border border-zinc-700"
            >
              <option value="">不限连接协议</option>
              <option value="Rdp">仅 RDP</option>
              <option value="Ssh">仅 SSH</option>
              <option value="Krp">仅 KuKu KRP</option>
            </select>
            <button type="submit" className="px-3 py-1.5 rounded bg-sky-600 hover:bg-sky-500 text-white">
              {editingId ? "保存修改" : "新增智能分组"}
            </button>
          </div>
          {error && <div className="text-rose-400">{error}</div>}
        </form>

        <div className="flex-1 overflow-y-auto divide-y divide-zinc-800 border border-zinc-800 rounded-xl">
          {catalog.smartGroups.length === 0 ? (
            <div className="p-6 text-center text-zinc-500">暂无智能分组规则</div>
          ) : (
            catalog.smartGroups.map((sg) => (
              <div
                key={sg.id}
                className={`flex items-center justify-between px-3 py-2 ${
                  editingId === sg.id ? "bg-emerald-950/20" : ""
                }`}
              >
                <div className="min-w-0">
                  <div className="font-medium text-zinc-100">
                    {sg.name}{" "}
                    <span className="text-sky-400 font-mono text-[11px]">
                      ({(catalog.smartGroupMatches[sg.id] ?? []).length} 台匹配)
                    </span>
                  </div>
                  <div className="text-[11px] font-mono text-zinc-500 truncate">{sg.ruleJson}</div>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <button
                    onClick={() => {
                      setEditingId(sg.id);
                      setEditingSortOrder(sg.sortOrder);
                      setName(sg.name);
                      let kw = "";
                      const tags: string[] = [];
                      let os = "";
                      let proto = "";
                      try {
                        const parsed = JSON.parse(sg.ruleJson);
                        const rules: Array<{ kind?: string; value?: string }> = Array.isArray(
                          parsed?.rules
                        )
                          ? parsed.rules
                          : [];
                        for (const r of rules) {
                          if (r.kind === "nameOrHost" && r.value) kw = r.value;
                          else if (r.kind === "tag" && r.value) tags.push(r.value);
                          else if (r.kind === "os" && r.value) os = r.value;
                          else if (r.kind === "protocol" && r.value) proto = r.value;
                        }
                      } catch {}
                      setKeyword(kw);
                      setTag(tags.join(", "));
                      setOsFilter(os);
                      setProtoFilter(proto);
                      setError(null);
                    }}
                    className="p-1.5 rounded hover:bg-zinc-800 text-zinc-400 hover:text-sky-400"
                    title="编辑智能分组"
                  >
                    <Pencil size={13} />
                  </button>
                  <button
                    onClick={() =>
                      void invoke("delete_smart_group", { smartGroupId: sg.id })
                        .then(() => {
                          if (editingId === sg.id) resetForm();
                        })
                        .catch((err) => setError(String(err)))
                    }
                    className="p-1.5 rounded hover:bg-rose-950 text-rose-400"
                    title="删除智能分组"
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 11. CSV / JSON 导入预览弹窗（对应老版 ImportPreviewDialog，含重复策略选择）
// =========================================================================

export interface ImportPreviewData {
  path: string;
  totalRows: number;
  validRows: number;
  duplicateRows: number;
  invalidRows: number;
  sampleLines: string[];
}

export const ImportPreviewModal: React.FC<{
  preview: ImportPreviewData;
  onClose: () => void;
  onImported: (summary: { created: number; updated: number; skipped: number }) => void;
}> = ({ preview, onClose, onImported }) => {
  const [policy, setPolicy] = useState<"skip" | "overwrite" | "merge">("skip");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEscapeClose(onClose, !busy);

  const runImport = async () => {
    setBusy(true);
    setError(null);
    try {
      const res = await invoke<{ created: number; updated: number; skipped: number }>(
        "import_servers_list_file",
        { path: preview.path, policy }
      );
      onImported(res);
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <div className="w-[540px] max-w-[95vw] max-h-[84vh] flex flex-col rounded-2xl border border-zinc-800 bg-zinc-900 p-5 shadow-2xl space-y-3 text-xs text-zinc-200">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">导入服务器清单预览（CSV / JSON）</h2>
          <button onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        <div className="p-3 rounded-xl bg-zinc-950 border border-zinc-800 flex flex-wrap gap-4 font-mono">
          <span>总计：{preview.totalRows}</span>
          <span className="text-emerald-400">有效：{preview.validRows}</span>
          <span className="text-amber-400">重复：{preview.duplicateRows}</span>
          <span className="text-rose-400">无效：{preview.invalidRows}</span>
        </div>

        <div className="space-y-1.5">
          <div className="text-zinc-400">重复条目处理方式（同主机 + 同端口视为重复）</div>
          <div className="flex items-center gap-4">
            {(
              [
                { id: "skip", label: "跳过重复" },
                { id: "overwrite", label: "覆盖重复" },
                { id: "merge", label: "智能合并（补全空白）" },
              ] as const
            ).map((opt) => (
              <label key={opt.id} className="flex items-center gap-1.5 cursor-pointer">
                <input
                  type="radio"
                  name="dupPolicy"
                  checked={policy === opt.id}
                  onChange={() => setPolicy(opt.id)}
                />
                <span>{opt.label}</span>
              </label>
            ))}
          </div>
        </div>

        <div className="flex-1 min-h-[140px] max-h-[260px] overflow-y-auto rounded-xl bg-zinc-950 border border-zinc-800 p-2.5 font-mono text-[11px] space-y-1">
          {preview.sampleLines.length === 0 ? (
            <div className="text-zinc-500">无可预览的有效记录</div>
          ) : (
            preview.sampleLines.map((line, i) => (
              <div key={i} className="text-zinc-300 truncate">
                {line}
              </div>
            ))
          )}
        </div>

        {error && <div className="text-rose-400">{error}</div>}

        <div className="flex justify-end gap-2">
          <button onClick={onClose} className="px-3.5 py-1.5 rounded-lg bg-zinc-800">
            取消
          </button>
          <button
            disabled={busy || preview.validRows === 0}
            onClick={() => void runImport()}
            className="px-4 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 text-white font-medium"
          >
            {busy ? "导入中..." : "开始导入"}
          </button>
        </div>
      </div>
    </div>
  );
};

// =========================================================================
// 12. 交互式 RDP NLA / RD 网关身份验证弹窗（对齐系统 mstsc.exe 凭据输入体验）
// =========================================================================

export interface RdpAuthPromptData {
  sessionId: string;
  promptId?: string | null;
  serverId?: string | null;
  title: string;
  host: string;
  port: number;
  username: string;
  domain: string;
  isGateway: boolean;
}

export const RdpAuthPromptModal: React.FC<{
  prompt: RdpAuthPromptData;
  onSubmit: (payload: {
    username: string;
    domain: string;
    password: string;
    saveToServer: boolean;
  }) => void;
  onCancel: () => void;
}> = ({ prompt, onSubmit, onCancel }) => {
  const [username, setUsername] = useState(prompt.username || "Administrator");
  const [domain, setDomain] = useState(prompt.domain || "");
  const [password, setPassword] = useState("");
  const [showPass, setShowPass] = useState(false);
  const [saveToServer, setSaveToServer] = useState(false);

  useEffect(() => {
    setUsername(prompt.username || "Administrator");
    setDomain(prompt.domain || "");
    setPassword("");
    setSaveToServer(false);
  }, [prompt.promptId, prompt.sessionId, prompt.username, prompt.domain]);

  useEscapeClose(onCancel);

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    onSubmit({
      username: username.trim(),
      domain: domain.trim(),
      password,
      saveToServer: Boolean(saveToServer && prompt.serverId && !prompt.isGateway),
    });
  };

  const hasInitialUser = Boolean(prompt.username?.trim());

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <form
        onSubmit={handleSubmit}
        className="w-[430px] max-w-[94vw] rounded-2xl ku-popover p-5 space-y-4 text-xs"
      >
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-2.5 min-w-0">
            <div className="w-8 h-8 rounded-xl bg-sky-500/15 text-sky-400 flex items-center justify-center shrink-0">
              <KeyRound size={16} />
            </div>
            <div className="min-w-0">
              <h2 className="text-sm font-semibold truncate">
                {prompt.isGateway ? "RD 网关身份验证" : "Windows 远程桌面身份验证 (NLA)"}
              </h2>
              <p className="text-[11px] ku-muted font-mono truncate">
                {prompt.title} · {prompt.host}:{prompt.port}
              </p>
            </div>
          </div>
          <button
            type="button"
            onClick={onCancel}
            className="p-1 rounded-md ku-stage-btn shrink-0"
            title="取消"
          >
            <X size={15} />
          </button>
        </div>

        <p className="text-[11px] ku-muted leading-relaxed">
          {prompt.isGateway
            ? "目标远程桌面网关要求验证登录凭据，请输入网关账号和密码。"
            : "目标 Windows 主机启用了网络级身份验证 (NLA)，请输入登录凭据以建立加密会话。"}
        </p>

        <div className="space-y-2.5">
          <div>
            <label className="block mb-1 ku-muted">用户名（支持 DOMAIN\用户名 或 邮箱账号）</label>
            <input
              type="text"
              autoFocus={!hasInitialUser}
              value={username}
              onChange={(e) => setUsername(e.target.value)}
              placeholder="例如 Administrator"
              className="w-full px-3 py-2 rounded-lg ku-input text-xs"
              required
            />
          </div>

          <div>
            <label className="block mb-1 ku-muted">密码（空密码账户可直接留空连接）</label>
            <div className="relative">
              <input
                type={showPass ? "text" : "password"}
                autoFocus={hasInitialUser}
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="输入 Windows 登录密码"
                className="w-full px-3 py-2 pr-9 rounded-lg ku-input text-xs"
              />
              <button
                type="button"
                onClick={() => setShowPass((v) => !v)}
                className="absolute right-2 top-1/2 -translate-y-1/2 p-1 rounded ku-stage-btn"
                title={showPass ? "隐藏密码" : "显示密码"}
                tabIndex={-1}
              >
                {showPass ? <EyeOff size={13} /> : <Eye size={13} />}
              </button>
            </div>
          </div>

          <div>
            <label className="block mb-1 ku-muted">域（可选，本地账户留空即可）</label>
            <input
              type="text"
              value={domain}
              onChange={(e) => setDomain(e.target.value)}
              placeholder="可选，如 CORP"
              className="w-full px-3 py-2 rounded-lg ku-input text-xs"
            />
          </div>

          {prompt.serverId && !prompt.isGateway && (
            <label className="flex items-center gap-2 pt-0.5 cursor-pointer select-none">
              <input
                type="checkbox"
                checked={saveToServer}
                onChange={(e) => setSaveToServer(e.target.checked)}
                className="rounded"
              />
              <span className="ku-muted">加密保存到凭据库并绑定到此服务器（下次免输密码）</span>
            </label>
          )}
        </div>

        <div className="flex justify-end gap-2 pt-1">
          <button
            type="button"
            onClick={onCancel}
            className="px-3.5 py-1.5 rounded-lg ku-chip hover:opacity-90"
          >
            取消
          </button>
          <button
            type="submit"
            className="px-4 py-1.5 rounded-lg ku-primary-btn font-medium"
          >
            验证并连接
          </button>
        </div>
      </form>
    </div>
  );
};

// =========================================================================
// 13. 交互式 SSH 密码 / 私钥身份验证弹窗
// =========================================================================

export interface SshAuthPromptData {
  sessionId: string;
  promptId?: string | null;
  serverId?: string | null;
  title: string;
  host: string;
  port: number;
  username: string;
  message?: string | null;
}

export const SshAuthPromptModal: React.FC<{
  prompt: SshAuthPromptData;
  onSubmit: (payload: {
    username: string;
    password: string | null;
    privateKeyPath: string | null;
    passphrase: string | null;
    saveToServer: boolean;
  }) => void;
  onCancel: () => void;
}> = ({ prompt, onSubmit, onCancel }) => {
  const [authMode, setAuthMode] = useState<"password" | "key">("password");
  const [username, setUsername] = useState(prompt.username || "root");
  const [password, setPassword] = useState("");
  const [privateKeyPath, setPrivateKeyPath] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [showPass, setShowPass] = useState(false);
  const [saveToServer, setSaveToServer] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    setAuthMode("password");
    setUsername(prompt.username || "root");
    setPassword("");
    setPrivateKeyPath("");
    setPassphrase("");
    setSaveToServer(false);
    setErr(null);
  }, [prompt.promptId, prompt.sessionId, prompt.username]);

  useEscapeClose(onCancel);

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!username.trim()) {
      setErr("请填写 SSH 用户名");
      return;
    }
    if (authMode === "key" && !privateKeyPath.trim()) {
      setErr("请选择或填写 SSH 私钥路径");
      return;
    }
    setErr(null);
    onSubmit({
      username: username.trim(),
      password: authMode === "password" ? password : null,
      privateKeyPath: authMode === "key" ? privateKeyPath.trim() : null,
      passphrase: authMode === "key" ? (passphrase || null) : null,
      saveToServer: Boolean(saveToServer && prompt.serverId),
    });
  };

  const hasInitialUser = Boolean(prompt.username?.trim());

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-sm">
      <form
        onSubmit={handleSubmit}
        className="w-[440px] max-w-[94vw] rounded-2xl ku-popover p-5 space-y-4 text-xs"
      >
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-2.5 min-w-0">
            <div className="w-8 h-8 rounded-xl bg-emerald-500/15 text-emerald-400 flex items-center justify-center shrink-0">
              <KeyRound size={16} />
            </div>
            <div className="min-w-0">
              <h2 className="text-sm font-semibold truncate">Linux SSH 身份验证</h2>
              <p className="text-[11px] ku-muted font-mono truncate">
                {prompt.title} · {prompt.host}:{prompt.port}
              </p>
            </div>
          </div>
          <button
            type="button"
            onClick={onCancel}
            className="p-1 rounded-md ku-stage-btn shrink-0"
            title="取消"
          >
            <X size={15} />
          </button>
        </div>

        <p className="text-[11px] ku-muted leading-relaxed">
          {prompt.message || "请输入 SSH 登录密码或选择私钥文件以建立安全终端会话。"}
        </p>

        <div className="grid grid-cols-2 gap-1 p-1 rounded-xl ku-segment-bg">
          <button
            type="button"
            onClick={() => setAuthMode("password")}
            className={`py-1.5 rounded-lg font-medium transition ${
              authMode === "password" ? "ku-segment-active" : "ku-muted"
            }`}
          >
            密码认证
          </button>
          <button
            type="button"
            onClick={() => setAuthMode("key")}
            className={`py-1.5 rounded-lg font-medium transition ${
              authMode === "key" ? "ku-segment-active" : "ku-muted"
            }`}
          >
            SSH 私钥认证
          </button>
        </div>

        <div className="space-y-2.5">
          <div>
            <label className="block mb-1 ku-muted">用户名 *</label>
            <input
              type="text"
              autoFocus={!hasInitialUser}
              value={username}
              onChange={(e) => setUsername(e.target.value)}
              placeholder="例如 root / ubuntu"
              className="w-full px-3 py-2 rounded-lg ku-input text-xs font-mono"
              required
            />
          </div>

          {authMode === "password" ? (
            <div>
              <label className="block mb-1 ku-muted">登录密码</label>
              <div className="relative">
                <input
                  type={showPass ? "text" : "password"}
                  autoFocus={hasInitialUser}
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  placeholder="输入 SSH 登录密码"
                  className="w-full px-3 py-2 pr-9 rounded-lg ku-input text-xs"
                />
                <button
                  type="button"
                  onClick={() => setShowPass((v) => !v)}
                  className="absolute right-2 top-1/2 -translate-y-1/2 p-1 rounded ku-stage-btn"
                  title={showPass ? "隐藏密码" : "显示密码"}
                  tabIndex={-1}
                >
                  {showPass ? <EyeOff size={13} /> : <Eye size={13} />}
                </button>
              </div>
            </div>
          ) : (
            <>
              <div>
                <label className="block mb-1 ku-muted">私钥文件路径 *</label>
                <div className="flex gap-2">
                  <input
                    type="text"
                    value={privateKeyPath}
                    onChange={(e) => setPrivateKeyPath(e.target.value)}
                    placeholder="如 C:\Users\...\id_ed25519"
                    className="flex-1 px-3 py-2 rounded-lg ku-input text-xs font-mono"
                  />
                  <button
                    type="button"
                    onClick={async () => {
                      const p = await invoke<string | null>("pick_open_file", {
                        title: "选择 SSH 私钥文件",
                        extensions: [],
                      });
                      if (p) setPrivateKeyPath(p);
                    }}
                    className="px-3 py-2 rounded-lg ku-chip hover:opacity-90 shrink-0"
                  >
                    浏览...
                  </button>
                </div>
              </div>
              <div>
                <label className="block mb-1 ku-muted">私钥口令（未加密私钥留空）</label>
                <div className="relative">
                  <input
                    type={showPass ? "text" : "password"}
                    value={passphrase}
                    onChange={(e) => setPassphrase(e.target.value)}
                    placeholder="可选 Passphrase"
                    className="w-full px-3 py-2 pr-9 rounded-lg ku-input text-xs"
                  />
                  <button
                    type="button"
                    onClick={() => setShowPass((v) => !v)}
                    className="absolute right-2 top-1/2 -translate-y-1/2 p-1 rounded ku-stage-btn"
                    title={showPass ? "隐藏口令" : "显示口令"}
                    tabIndex={-1}
                  >
                    {showPass ? <EyeOff size={13} /> : <Eye size={13} />}
                  </button>
                </div>
              </div>
            </>
          )}

          {prompt.serverId && (
            <label className="flex items-center gap-2 pt-0.5 cursor-pointer select-none">
              <input
                type="checkbox"
                checked={saveToServer}
                onChange={(e) => setSaveToServer(e.target.checked)}
                className="rounded"
              />
              <span className="ku-muted">加密保存到凭据库并绑定到此服务器（下次免输凭据）</span>
            </label>
          )}
          {err && <div className="text-rose-400">{err}</div>}
        </div>

        <div className="flex justify-end gap-2 pt-1">
          <button
            type="button"
            onClick={onCancel}
            className="px-3.5 py-1.5 rounded-lg ku-chip hover:opacity-90"
          >
            取消
          </button>
          <button
            type="submit"
            className="px-4 py-1.5 rounded-lg ku-primary-btn font-medium"
          >
            验证并连接
          </button>
        </div>
      </form>
    </div>
  );
};
