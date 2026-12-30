import React, { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  BookmarkPlus,
  ChevronDown,
  ChevronRight,
  Clock,
  Folder,
  FolderPlus,
  Layers,
  Monitor,
  Play,
  Plus,
  Radar,
  Search,
  Sparkles,
  Star,
  Trash2,
  Wifi,
  X,
  Zap,
} from "lucide-react";
import { TuxIcon } from "../icons/TuxIcon";
import {
  COLOR_TAG_DOT,
  effectiveProtocol,
  parseColorTag,
  type CatalogSnapshot,
  type KrpDiscoveredPeer,
  type PortProbeResult,
  type ServerGroup,
  type ServerItem,
} from "../types";

interface Props {
  catalog: CatalogSnapshot | null;
  probes: Record<string, PortProbeResult>;
  onProbeServer: (srv: ServerItem) => void;
  onConnectServer: (srv: ServerItem) => void;
  onBatchConnectGroup: (serverIds: string[]) => void;
  onQuickConnect: (protocol: "rdp" | "ssh" | "krp", target: string) => Promise<boolean> | void;
  onAddServer: (groupId?: string) => void;
  onEditServer: (srv: ServerItem) => void;
  onDeleteServer: (srv: ServerItem) => void;
  onToggleFavorite: (srv: ServerItem, fav: boolean) => void;
  onBatchAdd: (groupId?: string) => void;
  onAddGroup: (parentId?: string) => void;
  onEditGroup: (group: ServerGroup) => void;
  onDeleteGroup: (group: ServerGroup) => void;
  onConnectDiscoveredKrp: (peer: KrpDiscoveredPeer) => void;
  onSaveDiscoveredKrp?: (peer: KrpDiscoveredPeer) => void;
  onClose?: () => void;
  onNotify: (msg: string) => void;
}

type ContextMenuState =
  | { x: number; y: number; kind: "server"; server: ServerItem }
  | { x: number; y: number; kind: "group"; group: ServerGroup }
  | null;

export const CatalogDrawer: React.FC<Props> = ({
  catalog,
  probes,
  onProbeServer,
  onConnectServer,
  onBatchConnectGroup,
  onQuickConnect,
  onAddServer,
  onEditServer,
  onDeleteServer,
  onToggleFavorite,
  onBatchAdd,
  onAddGroup,
  onEditGroup,
  onDeleteGroup,
  onConnectDiscoveredKrp,
  onSaveDiscoveredKrp,
  onClose,
  onNotify,
}) => {
  const [search, setSearch] = useState("");
  const [quickInput, setQuickInput] = useState("");
  const [quickProto, setQuickProto] = useState<"rdp" | "ssh" | "krp">("rdp");
  const [section, setSection] = useState<"tree" | "fav" | "recent" | "smart" | "lan">("tree");
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  const [ctxMenu, setCtxMenu] = useState<ContextMenuState>(null);
  const [lanPeers, setLanPeers] = useState<KrpDiscoveredPeer[]>([]);
  const [scanningLan, setScanningLan] = useState(false);

  const favSet = useMemo(() => new Set(catalog?.favorites ?? []), [catalog]);

  const filteredServers = useMemo(() => {
    const all = catalog?.servers ?? [];
    const q = search.trim().toLowerCase();
    if (!q) return all;
    return all.filter(
      (s) =>
        s.name.toLowerCase().includes(q) ||
        s.host.toLowerCase().includes(q) ||
        (s.notes ?? "").toLowerCase().includes(q) ||
        (s.tagsJson ?? "").toLowerCase().includes(q)
    );
  }, [catalog, search]);

  const filteredServerIds = useMemo(
    () => new Set(filteredServers.map((s) => s.id)),
    [filteredServers]
  );

  const serverMap = useMemo(() => {
    const m = new Map<string, ServerItem>();
    for (const s of catalog?.servers ?? []) m.set(s.id, s);
    return m;
  }, [catalog]);

  useEffect(() => {
    if (!ctxMenu) return;
    const onOutside = () => setCtxMenu(null);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setCtxMenu(null);
    };
    window.addEventListener("mousedown", onOutside);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onOutside);
      window.removeEventListener("keydown", onKey);
    };
  }, [ctxMenu]);

  const handleScanLan = async () => {
    setScanningLan(true);
    try {
      const peers = await invoke<KrpDiscoveredPeer[]>("krp_scan_lan", { timeoutMs: 1500 });
      setLanPeers(peers);
      if (peers.length === 0) onNotify("局域网 UDP 17588 未发现正在广播的 KuKu 被控端");
    } catch (e) {
      onNotify(`局域网扫描失败：${String(e)}`);
    } finally {
      setScanningLan(false);
    }
  };

  const renderServerRow = (srv: ServerItem, depth = 0) => {
    const proto = effectiveProtocol(srv);
    const color = parseColorTag(srv.settingsJson);
    const probe = probes[srv.id] ?? probes[`${srv.host}:${srv.port}`];
    const isFav = favSet.has(srv.id);
    const protoPill =
      proto === "krp"
        ? "bg-violet-500/15 text-violet-400 border-violet-500/25"
        : proto === "ssh"
        ? "bg-emerald-500/15 text-emerald-400 border-emerald-500/25"
        : "bg-sky-500/15 text-sky-400 border-sky-500/25";

    return (
      <div
        key={srv.id}
        style={{ paddingLeft: `${8 + depth * 14}px` }}
        onDoubleClick={() => onConnectServer(srv)}
        onMouseEnter={() => {
          if (!probe && proto !== "krp") onProbeServer(srv);
        }}
        onContextMenu={(e) => {
          e.preventDefault();
          // 红线 #29：右键菜单显式绑定当前节点对象，绝不读全局选中态
          setCtxMenu({ x: e.clientX, y: e.clientY, kind: "server", server: srv });
        }}
        className="group flex items-center gap-2 pr-2 py-1.5 rounded-xl hover:bg-zinc-800/70 cursor-pointer text-xs select-none transition-colors"
      >
        <span
          className={`w-1.5 h-1.5 rounded-full shrink-0 ${
            probe
              ? probe.reachable
                ? "bg-emerald-400"
                : "bg-rose-500"
              : "bg-zinc-600"
          }`}
          title={
            probe
              ? probe.reachable
                ? `在线 (${probe.latencyMs ?? 0}ms)`
                : "端口不可达"
              : "悬停探测在线状态"
          }
        />

        {proto === "rdp" ? (
          <Monitor size={13} className="text-sky-400 shrink-0" />
        ) : proto === "ssh" ? (
          <TuxIcon size={13} className="text-emerald-400 shrink-0" />
        ) : (
          <Wifi size={13} className="text-violet-400 shrink-0" />
        )}

        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            {color && COLOR_TAG_DOT[color] && (
              <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${COLOR_TAG_DOT[color]}`} />
            )}
            <span className="truncate font-medium text-zinc-200">{srv.name}</span>
            {isFav && <Star size={10} className="text-amber-400 fill-amber-400 shrink-0" />}
          </div>
          <div className="flex items-center gap-1.5 text-[10px] font-mono text-zinc-500 truncate">
            <span className={`px-1 py-[1px] rounded border text-[9px] font-sans font-semibold uppercase ${protoPill}`}>
              {proto}
            </span>
            <span className="truncate">
              {srv.host}:{srv.port}
              {probe?.reachable && probe.latencyMs != null ? ` · ${probe.latencyMs}ms` : ""}
            </span>
          </div>
        </div>

        <button
          onClick={(e) => {
            e.stopPropagation();
            onConnectServer(srv);
          }}
          className="opacity-0 group-hover:opacity-100 p-1.5 rounded-lg ku-primary-btn shadow-xs"
          title="连接"
        >
          <Play size={11} />
        </button>
      </div>
    );
  };

  const collectGroupTreeServerList = (groupId: string, list: ServerItem[]): ServerItem[] => {
    const groups = catalog?.groups ?? [];
    const ids = new Set<string>();
    const queue = [groupId];
    while (queue.length > 0) {
      const cur = queue.shift()!;
      if (ids.has(cur)) continue;
      ids.add(cur);
      for (const g of groups) {
        if (g.parentId === cur && !ids.has(g.id)) {
          queue.push(g.id);
        }
      }
    }
    return list.filter((s) => ids.has(s.groupId));
  };

  const searchActive = search.trim().length > 0;

  const renderGroupBranch = (parentId: string | null, depth = 0): React.ReactNode => {
    const groups = (catalog?.groups ?? []).filter((g) => (g.parentId ?? null) === parentId);
    return groups.map((g) => {
      const childrenServers = filteredServers.filter((s) => s.groupId === g.id);
      const subtreeServers = collectGroupTreeServerList(g.id, filteredServers);
      if (searchActive && subtreeServers.length === 0) {
        return null;
      }
      // 搜索激活时自动展开包含命中结果的分组，防止命中服务器藏在折叠组内不可见
      const isClosed = searchActive ? false : !!collapsed[g.id];
      return (
        <div key={g.id}>
          <div
            style={{ paddingLeft: `${6 + depth * 12}px` }}
            onClick={() => setCollapsed((m) => ({ ...m, [g.id]: !m[g.id] }))}
            onContextMenu={(e) => {
              e.preventDefault();
              setCtxMenu({ x: e.clientX, y: e.clientY, kind: "group", group: g });
            }}
            className="flex items-center gap-1.5 pr-2 py-1 rounded-md hover:bg-zinc-800/60 cursor-pointer text-xs text-zinc-300 select-none group"
          >
            {isClosed ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
            <Folder size={13} className="text-amber-400/90 shrink-0" />
            <span className="truncate font-medium flex-1">{g.name}</span>
            <span className="text-[10px] text-zinc-500 font-mono">{subtreeServers.length}</span>
          </div>
          {!isClosed && (
            <div>
              {renderGroupBranch(g.id, depth + 1)}
              {childrenServers.map((s) => renderServerRow(s, depth + 1))}
            </div>
          )}
        </div>
      );
    });
  };

  return (
    <div
      className="w-72 shrink-0 h-full ku-drawer flex flex-col select-none relative"
      onClick={() => ctxMenu && setCtxMenu(null)}
    >
      {/* 搜索与快速连接 */}
      <div className="p-2.5 space-y-2 border-b ku-divider">
        <div className="flex items-center gap-1.5">
          <div className="flex-1 min-w-0 flex items-center gap-1.5 px-2.5 py-1.5 rounded-xl ku-input">
            <Search size={13} className="text-zinc-500 shrink-0" />
            <input
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="搜索主机、IP、标签..."
              className="flex-1 min-w-0 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-500"
            />
          </div>
          {onClose && (
            <button
              type="button"
              onClick={onClose}
              className="p-1.5 rounded-lg ku-stage-btn shrink-0"
              title="收起服务器列表浮窗 (Esc)"
            >
              <X size={13} />
            </button>
          )}
        </div>

        <form
          onSubmit={async (e) => {
            e.preventDefault();
            const target = quickInput.trim();
            if (!target) return;
            const res = await onQuickConnect(quickProto, target);
            if (res !== false) {
              setQuickInput("");
            }
          }}
          className="flex items-center gap-1"
        >
          <select
            value={quickProto}
            onChange={(e) => setQuickProto(e.target.value as "rdp" | "ssh" | "krp")}
            className="rounded-lg ku-input px-1.5 py-1 text-[11px] font-medium"
          >
            <option value="rdp">RDP</option>
            <option value="ssh">SSH</option>
            <option value="krp">KRP</option>
          </select>
          <input
            value={quickInput}
            onChange={(e) => setQuickInput(e.target.value)}
            placeholder={quickProto === "krp" ? "IP:17582 或 9位码" : "快速连接 IP[:Port]"}
            className="flex-1 min-w-0 rounded-lg ku-input px-2 py-1 text-[11px] font-mono outline-none"
          />
          <button
            type="submit"
            className="p-1.5 rounded-lg ku-primary-btn"
            title="立即快速连接"
          >
            <Zap size={12} />
          </button>
        </form>

        {/* 视图切换与新建操作 */}
        <div className="flex items-center justify-between pt-0.5">
          <div className="flex items-center gap-0.5 p-0.5 rounded-lg ku-segment-bg text-[11px]">
            {[
              { id: "tree", icon: Layers, label: "全部" },
              { id: "fav", icon: Star, label: "收藏" },
              { id: "recent", icon: Clock, label: "最近" },
              { id: "smart", icon: Sparkles, label: "智能" },
              { id: "lan", icon: Radar, label: "局域网发现" },
            ].map((it) => {
              const Icon = it.icon;
              return (
                <button
                  key={it.id}
                  onClick={() => {
                    setSection(it.id as typeof section);
                    if (it.id === "lan" && lanPeers.length === 0) void handleScanLan();
                  }}
                  className={`px-1.5 py-1 rounded-md flex items-center gap-1 transition ${
                    section === it.id
                      ? "ku-segment-active font-medium"
                      : "ku-muted hover:text-zinc-200"
                  }`}
                  title={it.label}
                >
                  <Icon size={12} />
                </button>
              );
            })}
          </div>
          <div className="flex items-center gap-1">
            <button
              onClick={() => onAddGroup()}
              className="p-1.5 rounded-lg ku-stage-btn"
              title="新建分组"
            >
              <FolderPlus size={13} />
            </button>
            <button
              onClick={() => onAddServer()}
              className="px-2.5 py-1 rounded-lg ku-primary-btn text-[11px] font-medium flex items-center gap-1"
              title="添加服务器"
            >
              <Plus size={12} /> 添加
            </button>
          </div>
        </div>
      </div>

      {/* 主目录内容 */}
      <div className="flex-1 overflow-y-auto p-1.5 space-y-1">
        {section === "tree" && (
          <>
            {renderGroupBranch(null, 0)}
            {searchActive && filteredServers.length === 0 && (catalog?.servers.length ?? 0) > 0 && (
              <div className="p-6 text-center text-xs text-zinc-500 space-y-1.5">
                <p>未找到匹配「{search.trim()}」的服务器</p>
                <button
                  onClick={() => setSearch("")}
                  className="px-2.5 py-1 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-300"
                >
                  清空搜索词
                </button>
              </div>
            )}
            {(catalog?.servers.length ?? 0) === 0 && (
              <div className="p-6 text-center text-xs text-zinc-500 space-y-2">
                <p>暂无服务器资产</p>
                <div className="flex justify-center gap-2">
                  <button
                    onClick={() => onAddServer()}
                    className="px-2.5 py-1 rounded bg-sky-600 text-white"
                  >
                    新增服务器
                  </button>
                  <button
                    onClick={() => onBatchAdd()}
                    className="px-2.5 py-1 rounded bg-zinc-800 text-zinc-300"
                  >
                    批量添加
                  </button>
                </div>
              </div>
            )}
          </>
        )}

        {section === "fav" && (
          <div className="space-y-0.5">
            {filteredServers
              .filter((s) => favSet.has(s.id))
              .map((s) => renderServerRow(s, 0))}
          </div>
        )}

        {section === "recent" && (
          <div className="space-y-0.5">
            {(catalog?.recents ?? [])
              .map((r) => serverMap.get(r.serverId))
              .filter((s): s is ServerItem => !!s && filteredServerIds.has(s.id))
              .map((s) => renderServerRow(s, 0))}
          </div>
        )}

        {section === "smart" && (
          <div className="space-y-2">
            {(catalog?.smartGroups ?? []).map((sg) => {
              const ids = (catalog?.smartGroupMatches[sg.id] ?? []).filter((id) =>
                filteredServerIds.has(id)
              );
              return (
                <div key={sg.id} className="space-y-0.5">
                  <div className="px-2 py-1 text-[11px] font-semibold text-violet-300 flex items-center justify-between">
                    <span>{sg.name}</span>
                    <span className="font-mono text-zinc-500">{ids.length}</span>
                  </div>
                  {ids
                    .map((id) => serverMap.get(id))
                    .filter((s): s is ServerItem => !!s)
                    .map((s) => renderServerRow(s, 1))}
                </div>
              );
            })}
            {(catalog?.smartGroups.length ?? 0) === 0 && (
              <div className="p-4 text-center text-xs text-zinc-500">
                暂无智能分组（可点击最左侧栏 ✨ 图标管理动态规则）
              </div>
            )}
          </div>
        )}

        {section === "lan" && (
          <div className="space-y-2 p-1">
            <div className="flex items-center justify-between text-xs px-0.5">
              <span className="ku-muted font-medium">KuKu 局域网发现 · UDP 17588</span>
              <button
                onClick={() => void handleScanLan()}
                disabled={scanningLan}
                className="px-2.5 py-0.5 rounded-lg ku-primary-btn text-[11px] font-medium disabled:opacity-50"
              >
                {scanningLan ? "扫描中..." : "刷新"}
              </button>
            </div>
            {lanPeers.length === 0 && !scanningLan && (
              <div className="p-4 rounded-xl ku-card text-center text-[11px] ku-muted space-y-1.5">
                <p>暂未扫描到局域网 KuKu 被控端</p>
                <p className="text-[10px]">请确认目标主机已开启 KuKu 被控端局域网直连（TCP/UDP 17582）</p>
              </div>
            )}
            {lanPeers.map((peer) => (
              <div
                key={peer.hostId}
                onDoubleClick={() => onConnectDiscoveredKrp(peer)}
                className="p-2.5 rounded-xl ku-card hover:border-violet-500/60 cursor-pointer space-y-1.5 text-xs transition"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="font-semibold truncate">{peer.hostName}</span>
                  <span className="text-[10px] px-1.5 py-0.5 rounded-md bg-violet-500/15 text-violet-400 border border-violet-500/25 shrink-0">
                    {peer.platform}
                  </span>
                </div>
                <div className="flex items-center justify-between gap-2 text-[11px] font-mono ku-muted">
                  <span className="truncate">
                    {peer.addr}
                    {peer.targetCount > 1 ? ` · ${peer.targetCount}屏` : ""}
                  </span>
                  <div className="flex items-center gap-1 shrink-0 font-sans">
                    {onSaveDiscoveredKrp && (
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          onSaveDiscoveredKrp(peer);
                        }}
                        className="px-1.5 py-0.5 rounded-md ku-chip hover:border-sky-500/60 text-[10px] flex items-center gap-0.5"
                        title="保存到服务器资产目录"
                      >
                        <BookmarkPlus size={10} /> 保存
                      </button>
                    )}
                    <button
                      onClick={(e) => {
                        e.stopPropagation();
                        onConnectDiscoveredKrp(peer);
                      }}
                      className="px-2 py-0.5 rounded-md ku-primary-btn text-[10px] font-medium"
                    >
                      直连
                    </button>
                  </div>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* 显式绑定目标节点的右键菜单（红线 #29） */}
      {ctxMenu && (
        <div
          style={{
            left: Math.max(8, Math.min(ctxMenu.x, window.innerWidth - 190)),
            top: Math.max(8, Math.min(ctxMenu.y, window.innerHeight - 260)),
          }}
          className="fixed z-50 w-44 rounded-xl ku-popover py-1 text-xs"
          onMouseDown={(e) => e.stopPropagation()}
          onClick={(e) => e.stopPropagation()}
        >
          {ctxMenu.kind === "server" ? (
            <>
              <button
                onClick={() => {
                  onConnectServer(ctxMenu.server);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800 text-sky-300"
              >
                立即连接
              </button>
              <button
                onClick={() => {
                  onEditServer(ctxMenu.server);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                编辑服务器
              </button>
              <button
                onClick={() => {
                  onToggleFavorite(ctxMenu.server, !favSet.has(ctxMenu.server.id));
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                {favSet.has(ctxMenu.server.id) ? "取消收藏" : "加入收藏"}
              </button>
              {effectiveProtocol(ctxMenu.server) === "rdp" && (
                <>
                  <button
                    onClick={async () => {
                      const srv = ctxMenu.server;
                      setCtxMenu(null);
                      try {
                        const path = await invoke<string | null>("pick_save_file", {
                          title: "导出标准 .rdp 文件（不含密码）",
                          defaultName: `${srv.name}.rdp`,
                          extensions: ["rdp"],
                        });
                        if (path) {
                          await invoke("export_server_rdp_file", { serverId: srv.id, path });
                          onNotify(`已导出 .rdp：${path}`);
                        }
                      } catch (err) {
                        onNotify(`导出 .rdp 失败：${String(err)}`);
                      }
                    }}
                    className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
                  >
                    导出 .rdp 文件
                  </button>
                  <button
                    onClick={() => {
                      const id = ctxMenu.server.id;
                      setCtxMenu(null);
                      void invoke("open_external_mstsc", { serverId: id }).catch((e) =>
                        onNotify(String(e))
                      );
                    }}
                    className="w-full text-left px-3 py-1.5 hover:bg-zinc-800 text-zinc-400"
                  >
                    用系统 mstsc 外部打开
                  </button>
                </>
              )}
              <button
                onClick={() => {
                  const srv = ctxMenu.server;
                  setCtxMenu(null);
                  void invoke("write_clipboard", { text: `${srv.host}:${srv.port}` })
                    .then(() => onNotify(`已复制地址：${srv.host}:${srv.port}`))
                    .catch(() => {});
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                复制主机地址
              </button>
              <div className="my-1 border-t border-zinc-800" />
              <button
                onClick={() => {
                  onDeleteServer(ctxMenu.server);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-rose-950 text-rose-400 flex items-center gap-1.5"
              >
                <Trash2 size={12} /> 删除服务器
              </button>
            </>
          ) : (
            <>
              <button
                onClick={() => {
                  const ids = collectGroupTreeServerList(
                    ctxMenu.group.id,
                    catalog?.servers ?? []
                  ).map((s) => s.id);
                  setCtxMenu(null);
                  if (ids.length > 0) onBatchConnectGroup(ids);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800 text-sky-300"
              >
                批量连接本组全部机器
              </button>
              <button
                onClick={() => {
                  const srvs = collectGroupTreeServerList(
                    ctxMenu.group.id,
                    catalog?.servers ?? []
                  );
                  setCtxMenu(null);
                  srvs.forEach((s) => onProbeServer(s));
                  if (srvs.length > 0) onNotify(`正在探测本组 ${srvs.length} 台机器在线状态...`);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                在线探测本组全部机器
              </button>
              <button
                onClick={() => {
                  onAddServer(ctxMenu.group.id);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                在此分组新增服务器
              </button>
              <button
                onClick={() => {
                  onBatchAdd(ctxMenu.group.id);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                在此分组批量添加
              </button>
              <button
                onClick={async () => {
                  const gid = ctxMenu.group.id;
                  setCtxMenu(null);
                  const path = await invoke<string | null>("pick_open_file", {
                    title: "选择要导入此分组的 RDCMan .rdg 文件",
                    extensions: ["rdg"],
                  });
                  if (path) {
                    try {
                      const rep = await invoke<{
                        groupsCreated: number;
                        serversCreated: number;
                        passwordsImported: number;
                        passwordsUndecryptable?: number;
                      }>("import_rdg_file", { path, targetParentGroupId: gid });
                      const und = rep.passwordsUndecryptable ?? 0;
                      onNotify(
                        `RDG 导入完成：${rep.groupsCreated} 组 / ${rep.serversCreated} 台 / ${rep.passwordsImported} 密码${
                          und > 0 ? `（${und} 项跨机密文无法解密，已保留主机与用户名）` : ""
                        }`
                      );
                    } catch (e) {
                      onNotify(`RDG 导入失败：${String(e)}`);
                    }
                  }
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                导入 RDG 到此分组...
              </button>
              <button
                onClick={() => {
                  onAddGroup(ctxMenu.group.id);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                新建子分组
              </button>
              <button
                onClick={() => {
                  onEditGroup(ctxMenu.group);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-zinc-800"
              >
                编辑分组
              </button>
              <div className="my-1 border-t border-zinc-800" />
              <button
                onClick={() => {
                  onDeleteGroup(ctxMenu.group);
                  setCtxMenu(null);
                }}
                className="w-full text-left px-3 py-1.5 hover:bg-rose-950 text-rose-400"
              >
                删除分组（机器自动迁往父组/未分组）
              </button>
            </>
          )}
        </div>
      )}
    </div>
  );
};
