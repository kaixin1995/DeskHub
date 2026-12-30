export type OsType = "Windows" | "Linux";
export type ConnectionProtocol = "Auto" | "Rdp" | "Ssh" | "Krp";
export type SshAuthType = "Password" | "PrivateKey";
export type VaultStatus = "NotInitialized" | "Locked" | "Unlocked";
export type SafetyMode = "readonly" | "copilot" | "autonomous";
export type LayoutMode = "single" | "twoCols" | "twoRows" | "quad";
export type FullscreenBarPosition = "top" | "left" | "right";
export type FullscreenTriggerMode = "handle" | "hotspot";
export type RemoteSessionState =
  | "Idle"
  | "Connecting"
  | "Connected"
  | "Disconnecting"
  | "Disconnected"
  | "Reconnecting"
  | "Failed";

export interface MonitorRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export interface MonitorMetrics {
  bounds: MonitorRect;
  workingArea: MonitorRect;
  dpiScaleX: number;
  dpiScaleY: number;
}

export interface RuntimeInfo {
  appVersion: string;
  rdpEngineName: string;
  rdpIsRealEngine: boolean;
  krpCloudDisabled: boolean;
  schemaVersion: number;
  databasePath: string;
  vaultStatus: VaultStatus;
  isDpapiMode: boolean;
  isDpapiUnreadable: boolean;
  monitors: MonitorMetrics[];
}

export interface ServerGroup {
  id: string;
  parentId?: string | null;
  name: string;
  sortOrder: number;
  settingsJson?: string | null;
  createdAt: string;
  updatedAt: string;
}

export interface ServerItem {
  id: string;
  groupId: string;
  name: string;
  host: string;
  port: number;
  osType: OsType;
  protocol: ConnectionProtocol;
  notes?: string | null;
  tagsJson?: string | null;
  credentialProfileId?: string | null;
  gatewayProfileId?: string | null;
  settingsJson?: string | null;
  sortOrder: number;
  createdAt: string;
  updatedAt: string;
}

export interface CredentialProfile {
  id: string;
  name: string;
  username: string;
  domain?: string | null;
  authType: SshAuthType;
  keyPath?: string | null;
  hasPassword: boolean;
  createdAt: string;
  updatedAt: string;
}

export interface GatewayProfile {
  id: string;
  name: string;
  hostname: string;
  port: number;
  credentialProfileId?: string | null;
  settingsJson?: string | null;
}

export interface SelfHostedRelay {
  id: string;
  name: string;
  wsUrl: string;
  serverPubkeyHex?: string | null;
  connectionMode: string;
  hasAccessKey: boolean;
}

export interface SmartGroup {
  id: string;
  name: string;
  ruleJson: string;
  sortOrder: number;
}

export interface RecentConnection {
  serverId: string;
  lastConnectedAt: string;
  resultCode?: number | null;
  connectionCount: number;
}

export interface SshKnownHost {
  host: string;
  port: number;
  fingerprint: string;
  keyTypeName: string;
  firstTrustedAt: string;
}

export interface KrpKnownHost {
  hostId: string;
  name: string;
  fingerprint: string;
  pubkeyHex: string;
  firstTrustedAt: string;
}

export interface CatalogSnapshot {
  groups: ServerGroup[];
  servers: ServerItem[];
  credentials: CredentialProfile[];
  gateways: GatewayProfile[];
  relays: SelfHostedRelay[];
  smartGroups: SmartGroup[];
  favorites: string[];
  recents: RecentConnection[];
  knownHosts: SshKnownHost[];
  krpKnownHosts: KrpKnownHost[];
  smartGroupMatches: Record<string, string[]>;
  vaultStatus: VaultStatus;
}

export interface PortProbeResult {
  host: string;
  port: number;
  reachable: boolean;
  latencyMs?: number | null;
}

export interface AiSettings {
  baseUrl: string;
  apiKey: string;
  model: string;
  reasoning: string;
  contextWindowTokens: number;
}

export interface QuickCommand {
  id: string;
  serverId?: string | null;
  name: string;
  command: string;
  autoEnter: boolean;
  category?: string | null;
}

export interface AuditEventRecord {
  id: string;
  at: string;
  action: string;
  targetId?: string | null;
  result: string;
  detailsJson?: string | null;
}

export interface ConnectedSessionDescriptor {
  sessionId: string;
  serverId?: string | null;
  title: string;
  host: string;
  port: number;
  protocol: "rdp" | "ssh" | "krp";
  colorTag?: string | null;
}

export interface HostSystemInfo {
  hostname: string;
  osName: string;
  kernel: string;
  arch: string;
  cpuCores: number;
  uptimeText: string;
}

export interface SshResourceFrame {
  cpuPercent: number;
  memUsedMb: number;
  memTotalMb: number;
  memPercent: number;
  diskUsedGb: number;
  diskTotalGb: number;
  diskPercent: number;
  netRxBytesPerSec: number;
  netTxBytesPerSec: number;
  load1m: number;
}

export interface SftpEntry {
  name: string;
  path: string;
  isDir: boolean;
  isSymlink: boolean;
  size: number;
  permissions: number;
  permissionsText: string;
  modifiedEpochSecs: number;
}

export interface SftpDirListing {
  cwd: string;
  entries: SftpEntry[];
}

export interface SftpTransferProgress {
  transferId: string;
  direction: "upload" | "download";
  localPath: string;
  remotePath: string;
  transferredBytes: number;
  totalBytes: number;
  done: boolean;
  cancelled: boolean;
  error?: string | null;
}

export interface ApprovalRequest {
  approvalId: string;
  toolName: string;
  summary: string;
  commandOrPath: string;
  unifiedDiff?: string | null;
  dangerWarning?: string | null;
}

export interface FileRollbackRecord {
  id: string;
  path: string;
  previousContent?: string | null;
  newContent: string;
  unifiedDiff: string;
  appliedAt: string;
  rolledBack: boolean;
}

export type AgentEvent =
  | { kind: "turnStarted"; runId: string }
  | { kind: "reasoningDelta"; runId: string; delta: string }
  | { kind: "contentDelta"; runId: string; delta: string }
  | { kind: "toolStarted"; runId: string; callId: string; toolName: string; arguments: string }
  | {
      kind: "toolFinished";
      runId: string;
      callId: string;
      toolName: string;
      success: boolean;
      outputPreview: string;
      rollbackId?: string | null;
      unifiedDiff?: string | null;
    }
  | { kind: "approvalRequired"; runId: string; request: ApprovalRequest }
  | { kind: "contextCompacted"; runId: string; beforeTokens: number; afterTokens: number }
  | { kind: "toolsFallbackActivated"; runId: string }
  | { kind: "usageUpdated"; runId: string; usedTokens: number; contextWindow: number }
  | { kind: "turnFinished"; runId: string; aborted: boolean; error?: string | null };

export interface KrpDiscoveredPeer {
  addr: string;
  hostId: string;
  hostName: string;
  platform: string;
  krpPort: number;
  requiresPin: boolean;
  targetCount: number;
}

export interface KrpRelayProbeView {
  reachable: boolean;
  rttMs?: number | null;
  serverVersion?: string | null;
  relayMode?: string | null;
  serverPubkeyHex?: string | null;
  pubkeyVerified: boolean;
}

export interface KrpTargetView {
  id: string;
  name: string;
  status: string;
  width: number;
  height: number;
  refreshRate: number;
  inputSupported?: boolean;
  missingPermissionsHint?: string | null;
  isVirtual?: boolean;
  supportsVirtualDisplay?: boolean;
  virtualDisplayReady?: boolean | null;
}

export interface KrpDisplayModeOptionView {
  width: number;
  height: number;
  isNative: boolean;
  hasHiDpi: boolean;
  hasLoDpi: boolean;
}

export interface KrpDisplayModesView {
  targetId: string;
  currentWidth: number;
  currentHeight: number;
  originalWidth: number;
  originalHeight: number;
  modes: KrpDisplayModeOptionView[];
  currentHiDpi: boolean;
  supportsHiDpi: boolean;
  currentScalePercent?: number | null;
  recommendedScalePercent?: number | null;
  scaleOptions: number[];
}

export interface KrpFrameWsEndpoint {
  wsUrl: string;
  ticket: string;
  hostId: string;
  remoteHostId: string;
  hostName: string;
  hostPlatform: string;
  hostPubkeyHex?: string | null;
  hostFingerprint?: string | null;
  targetId: string;
  targets: KrpTargetView[];
  transportLabel: string;
  encryptionLabel: string;
  isE2ee: boolean;
  enableAudio: boolean;
  preferYuv444: boolean;
  targetFps: number;
  initialQuality?: string;
  cursorCapture?: boolean;
  missingPermissionsHint?: string | null;
}

export interface KrpInputDiagnosticsView {
  connected: boolean;
  udpActive: boolean;
  targetId: string;
  cursorCapture: boolean;
  cursorShape: number;
  cursorVisible: boolean;
  lastInputAckGen: number;
  lastInputAckSeq: number;
  lastInputAckStatus: "none" | "acked" | "rejected_permission" | "rejected_paused" | "unsupported";
}

export interface KrpAuthPendingEvent {
  sessionId?: string | null;
  attemptId: string;
  hostId: string;
  hostName: string;
  requestId: string;
}

export interface KrpHostKeyChangedNotice {
  hostId: string;
  oldFingerprint: string;
  newFingerprint: string;
  message: string;
}

export interface SshSessionSnapshot {
  cwd: string;
  hostInfo?: HostSystemInfo | null;
  scrollback: string;
}

export type AppEvent =
  | { type: "catalogChanged" }
  | { type: "settingsChanged"; key: string; value: string }
  | { type: "vaultStatusChanged"; status: VaultStatus }
  | { type: "launchIntentReceived"; intent: { action: string; target?: string } }
  | {
      type: "sessionStateChanged";
      sessionId: string;
      protocol: "rdp" | "ssh" | "krp";
      state: RemoteSessionState;
      disconnectReason: number;
      disconnectLabel?: string | null;
      message?: string | null;
    }
  | {
      type: "rdpReconnectScheduled";
      sessionId: string;
      attempt: number;
      maxAttempts: number;
      delaySecs: number;
    }
  | { type: "rdpDesktopResized"; sessionId: string; width: number; height: number }
  | {
      type: "rdpAuthPrompt";
      sessionId: string;
      promptId: string;
      serverId?: string | null;
      title: string;
      host: string;
      port: number;
      username: string;
      domain: string;
      isGateway: boolean;
    }
  | { type: "sshOutput"; sessionId: string; dataUtf8Lossy: string }
  | { type: "sshCwdChanged"; sessionId: string; cwd: string }
  | { type: "sshHostInfo"; sessionId: string; info: HostSystemInfo }
  | { type: "sshResourceFrame"; sessionId: string; frame: SshResourceFrame }
  | {
      type: "sshHostKeyPrompt";
      sessionId: string;
      promptId: string;
      info: { host: string; port: number; keyType: string; fingerprintSha256: string };
      isChanged: boolean;
      previousFingerprint?: string | null;
    }
  | {
      type: "sshAuthPrompt";
      sessionId: string;
      promptId: string;
      serverId?: string | null;
      title: string;
      host: string;
      port: number;
      username: string;
    }
  | { type: "sftpTransferProgress"; sessionId: string; progress: SftpTransferProgress }
  | {
      type: "dangerCommandBlocked";
      sessionId: string;
      command: string;
      ruleName: string;
      description: string;
      critical: boolean;
      isMultiline?: boolean;
      fullInput?: string;
    }
  | { type: "aiAgentEvent"; sessionId: string; event: AgentEvent }
  | { type: "krpAuthPending"; notice: KrpAuthPendingEvent }
  | { type: "krpHostKeyChanged"; sessionId: string; notice: KrpHostKeyChangedNotice };

export interface KrpQuickConnectParams {
  mode: "auto" | "lan_direct" | "self_hosted_relay";
  directAddr?: string | null;
  host?: string | null;
  port?: number | null;
  peerCode?: string | null;
  relayId?: string | null;
  password?: string | null;
  targetFps?: number | null;
  enableAudio?: boolean;
  preferYuv444?: boolean;
}

export interface SessionTab {
  id: string;
  serverId?: string | null;
  protocol: "rdp" | "ssh" | "krp";
  title: string;
  host: string;
  port: number;
  state: RemoteSessionState;
  statusMessage?: string | null;
  colorTag?: string | null;
  desktopWidth: number;
  desktopHeight: number;
  reconnectPaused?: boolean;
  reconnectInfo?: { attempt: number; maxAttempts: number; delaySecs: number; paused: boolean } | null;
  krpEndpoint?: KrpFrameWsEndpoint | null;
  krpQuickParams?: KrpQuickConnectParams | null;
}

/**
 * 统一解析 `host:port` / `[ipv6]:port` / `[ipv6]` / 裸 IPv6 地址，严格校验端口为 1..65535 整数。
 */
export function parseHostPort(
  raw: string,
  defaultPort: number
): { host: string; port: number } | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  if (trimmed.startsWith("[")) {
    const closeIdx = trimmed.indexOf("]");
    if (closeIdx <= 1) return null;
    const host = trimmed.slice(1, closeIdx).trim();
    if (!host) return null;
    const rest = trimmed.slice(closeIdx + 1).trim();
    if (!rest) return { host, port: defaultPort };
    if (!rest.startsWith(":")) return null;
    const pStr = rest.slice(1).trim();
    if (!/^\d+$/.test(pStr)) return null;
    const port = Number(pStr);
    if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
    return { host, port };
  }

  // 裸 IPv6（含两个以上冒号）直接作为 host 使用默认端口
  const colonCount = (trimmed.match(/:/g) || []).length;
  if (colonCount > 1) {
    return { host: trimmed, port: defaultPort };
  }
  if (colonCount === 1) {
    const idx = trimmed.lastIndexOf(":");
    const host = trimmed.slice(0, idx).trim();
    const pStr = trimmed.slice(idx + 1).trim();
    if (!host) return null;
    if (!pStr) return { host, port: defaultPort };
    if (!/^\d+$/.test(pStr)) return null;
    const port = Number(pStr);
    if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
    return { host, port };
  }
  return { host: trimmed, port: defaultPort };
}

export function effectiveProtocol(s: Pick<ServerItem, "osType" | "protocol">): "rdp" | "ssh" | "krp" {
  if (s.protocol === "Krp") return "krp";
  if (s.protocol === "Ssh") return "ssh";
  if (s.protocol === "Rdp") return "rdp";
  return s.osType === "Linux" ? "ssh" : "rdp";
}

export function parseColorTag(settingsJson?: string | null): string | null {
  if (!settingsJson) return null;
  try {
    const obj = JSON.parse(settingsJson);
    return typeof obj.colorTag === "string" && obj.colorTag ? obj.colorTag : null;
  } catch {
    return null;
  }
}

export const COLOR_TAG_DOT: Record<string, string> = {
  red: "bg-rose-500",
  orange: "bg-orange-400",
  yellow: "bg-amber-400",
  green: "bg-emerald-500",
  blue: "bg-sky-500",
  purple: "bg-violet-500",
};

export interface WebServerStatus {
  running: boolean;
  bindHost: string;
  port: number;
  boundAddr?: string | null;
  tlsEnabled: boolean;
  autoStart: boolean;
  hasPassword: boolean;
  activeSessions: number;
  accessUrls: string[];
  tlsCertPath?: string | null;
  tlsKeyPath?: string | null;
  lastError?: string | null;
}
