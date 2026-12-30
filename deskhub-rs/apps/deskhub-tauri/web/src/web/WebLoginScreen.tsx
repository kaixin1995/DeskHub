import React, { useEffect, useState } from "react";
import { Eye, EyeOff, Globe, Lock, ShieldCheck, ShieldAlert } from "lucide-react";
import { webLogin } from "./webBridge";

interface Props {
  version: string;
  hasPassword: boolean;
  onAuthenticated: () => void;
}

export const WebLoginScreen: React.FC<Props> = ({ version, hasPassword, onAuthenticated }) => {
  const [password, setPassword] = useState("");
  const [showPwd, setShowPwd] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [cooldown, setCooldown] = useState<number>(0);

  const isHttps = typeof window !== "undefined" && window.location.protocol === "https:";
  const isLoopback =
    typeof window !== "undefined" &&
    (window.location.hostname === "127.0.0.1" || window.location.hostname === "localhost");

  useEffect(() => {
    if (cooldown <= 0) return;
    const t = window.setInterval(() => {
      setCooldown((prev) => (prev <= 1 ? 0 : prev - 1));
    }, 1000);
    return () => window.clearInterval(t);
  }, [cooldown]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy || cooldown > 0 || !password) return;
    setBusy(true);
    setError(null);
    const res = await webLogin(password);
    setBusy(false);
    if (res.ok) {
      setPassword("");
      onAuthenticated();
      return;
    }
    setError(res.error || "访问密码错误");
    if (res.retryAfterSecs && res.retryAfterSecs > 0) {
      setCooldown(res.retryAfterSecs);
    }
  };

  return (
    <div className="w-screen h-screen bg-[#09090b] text-zinc-100 flex items-center justify-center p-4 select-none relative overflow-hidden">
      {/* 柔和氛围背景 */}
      <div
        className="pointer-events-none absolute -top-40 left-1/2 -translate-x-1/2 w-[560px] h-[360px] rounded-full opacity-25 blur-3xl"
        style={{
          background: "radial-gradient(circle, rgba(37,99,235,0.65) 0%, rgba(14,165,233,0) 70%)",
        }}
      />

      <form
        onSubmit={handleSubmit}
        className="relative z-10 w-full max-w-[400px] rounded-2xl border border-zinc-800/90 bg-zinc-950/90 backdrop-blur-xl shadow-2xl p-6 space-y-5"
      >
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2.5">
            <div className="w-9 h-9 rounded-xl bg-gradient-to-br from-blue-600 to-indigo-600 flex items-center justify-center text-base font-bold text-white shadow-lg shadow-blue-950/60">
              D
            </div>
            <div>
              <div className="flex items-center gap-1.5">
                <span className="text-base font-semibold tracking-tight text-white">DeskHub</span>
                <span className="px-1.5 py-0.5 rounded-full text-[10px] font-mono bg-zinc-800 text-zinc-300 border border-zinc-700/70">
                  v{version}
                </span>
              </div>
              <div className="text-[11px] text-zinc-400 flex items-center gap-1">
                <Globe size={11} className="text-sky-400" />
                Web 远程工作台 · RDP / SSH / KuKu / AI Ops
              </div>
            </div>
          </div>

          <span
            className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[10px] font-medium border ${
              isHttps
                ? "bg-emerald-950/60 text-emerald-300 border-emerald-700/60"
                : isLoopback
                ? "bg-sky-950/60 text-sky-300 border-sky-700/60"
                : "bg-amber-950/60 text-amber-300 border-amber-700/60"
            }`}
            title={
              isHttps
                ? "当前连接已启用 HTTPS TLS 加密传输"
                : isLoopback
                ? "本机回环访问"
                : "当前为局域网/明文 HTTP，公网暴露时强烈建议前置 HTTPS 反向代理"
            }
          >
            {isHttps ? <ShieldCheck size={11} /> : <ShieldAlert size={11} />}
            {isHttps ? "HTTPS" : isLoopback ? "LOCAL" : "HTTP"}
          </span>
        </div>

        {!hasPassword ? (
          <div className="rounded-xl border border-amber-600/40 bg-amber-950/30 p-3.5 text-xs text-amber-200 leading-relaxed">
            服务端尚未配置 Web 访问密码。请先在 DeskHub 桌面端「系统设置 → Web 工作台」中设置密码，或使用{" "}
            <code className="px-1 py-0.5 rounded bg-black/40 font-mono">
              DeskHub.exe --web --password &lt;密码&gt;
            </code>{" "}
            启动。
          </div>
        ) : (
          <>
            <div className="space-y-2">
              <label className="block text-xs text-zinc-300 font-medium">Web 访问密码</label>
              <div className="relative">
                <Lock
                  size={14}
                  className="absolute left-3 top-1/2 -translate-y-1/2 text-zinc-500 pointer-events-none"
                />
                <input
                  type={showPwd ? "text" : "password"}
                  autoFocus
                  autoComplete="current-password"
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  disabled={busy || cooldown > 0}
                  placeholder="请输入 DeskHub Web 访问密码"
                  className="w-full pl-9 pr-9 py-2.5 rounded-xl bg-zinc-900 border border-zinc-700/90 focus:border-sky-500 focus:outline-none text-sm text-white placeholder:text-zinc-500 disabled:opacity-50"
                />
                <button
                  type="button"
                  onClick={() => setShowPwd((v) => !v)}
                  className="absolute right-2.5 top-1/2 -translate-y-1/2 p-1 rounded text-zinc-400 hover:text-zinc-200"
                  tabIndex={-1}
                  title={showPwd ? "隐藏密码" : "显示密码"}
                >
                  {showPwd ? <EyeOff size={14} /> : <Eye size={14} />}
                </button>
              </div>
            </div>

            {error && (
              <div className="rounded-xl border border-rose-500/40 bg-rose-950/40 px-3 py-2 text-xs text-rose-200">
                {error}
                {cooldown > 0 && (
                  <span className="ml-1.5 font-mono text-rose-300">({cooldown}s)</span>
                )}
              </div>
            )}

            <button
              type="submit"
              disabled={busy || cooldown > 0 || !password}
              className="w-full py-2.5 rounded-xl bg-sky-600 hover:bg-sky-500 active:bg-sky-700 disabled:opacity-50 disabled:cursor-not-allowed text-white text-sm font-medium transition shadow-lg shadow-sky-950/40"
            >
              {busy
                ? "正在安全校验..."
                : cooldown > 0
                ? `安全冷却中 (${cooldown}s)`
                : "登录 DeskHub 工作台"}
            </button>
          </>
        )}

        <div className="pt-2 border-t border-zinc-800/80 text-[11px] text-zinc-500 leading-relaxed flex items-center justify-between">
          <span>PBKDF2 校验 · HttpOnly 会话 · 防爆破保护</span>
          <span className="font-mono text-zinc-600">{window.location.host}</span>
        </div>
      </form>
    </div>
  );
};
