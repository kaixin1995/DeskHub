import React, { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { KeyRound, Lock, ShieldCheck } from "lucide-react";
import type { VaultStatus } from "../types";

interface Props {
  onUnlocked: (status: VaultStatus) => void;
}

/** 红线 #4：主密码启用时启动自动锁库，需先解锁凭据库方可查看或使用已保存密码。 */
export const VaultLockScreen: React.FC<Props> = ({ onUnlocked }) => {
  const [mode, setMode] = useState<"master" | "recovery">("master");
  const [secret, setSecret] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!secret.trim()) {
      setError(mode === "master" ? "请输入主密码" : "请输入恢复密钥");
      return;
    }
    setLoading(true);
    setError(null);
    try {
      const cmd = mode === "master" ? "unlock_vault" : "unlock_vault_with_recovery";
      const payload =
        mode === "master" ? { masterPassword: secret } : { recoveryKey: secret.trim() };
      const status = await invoke<VaultStatus>(cmd, payload);
      setSecret("");
      onUnlocked(status);
    } catch (err) {
      // 红线 #30：解锁失败保留输入并明确标红错误
      setError(String(err));
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-zinc-950/95 backdrop-blur-md">
      <form
        onSubmit={handleSubmit}
        className="w-[420px] max-w-[92vw] rounded-2xl border border-zinc-800 bg-zinc-900/95 p-6 shadow-2xl space-y-4"
      >
        <div className="flex items-center gap-3">
          <div className="w-11 h-11 rounded-xl bg-sky-500/15 border border-sky-500/30 flex items-center justify-center text-sky-400">
            <Lock size={22} />
          </div>
          <div>
            <h1 className="text-base font-semibold text-zinc-100">DeskHub 凭据保险库已锁定</h1>
            <p className="text-xs text-zinc-400">
              {mode === "master"
                ? "请输入主密码解锁所有加密保存的 RDP / SSH / KRP 凭据"
                : "请输入 32 字节 Base32 恢复密钥以应急解锁"}
            </p>
          </div>
        </div>

        <div className="flex rounded-lg bg-zinc-950 p-1 border border-zinc-800 text-xs">
          <button
            type="button"
            onClick={() => {
              setMode("master");
              setError(null);
            }}
            className={`flex-1 py-1.5 rounded-md flex items-center justify-center gap-1.5 transition ${
              mode === "master" ? "bg-zinc-800 text-zinc-100 font-medium" : "text-zinc-400 hover:text-zinc-200"
            }`}
          >
            <ShieldCheck size={14} /> 主密码解锁
          </button>
          <button
            type="button"
            onClick={() => {
              setMode("recovery");
              setError(null);
            }}
            className={`flex-1 py-1.5 rounded-md flex items-center justify-center gap-1.5 transition ${
              mode === "recovery" ? "bg-zinc-800 text-zinc-100 font-medium" : "text-zinc-400 hover:text-zinc-200"
            }`}
          >
            <KeyRound size={14} /> 恢复密钥
          </button>
        </div>

        <div className="space-y-1.5">
          <input
            type={mode === "master" ? "password" : "text"}
            autoFocus
            value={secret}
            onChange={(e) => setSecret(e.target.value)}
            placeholder={mode === "master" ? "输入主密码..." : "XXXX-XXXX-XXXX-..."}
            className="w-full rounded-lg border border-zinc-700 bg-zinc-950 px-3 py-2 text-sm text-zinc-100 focus:border-sky-500 focus:outline-none font-mono"
          />
          {error && <p className="text-xs text-rose-400">{error}</p>}
        </div>

        <button
          type="submit"
          disabled={loading}
          className="w-full rounded-lg bg-sky-600 hover:bg-sky-500 disabled:opacity-50 py-2 text-sm font-medium text-white transition"
        >
          {loading ? "正在派生密钥并解锁..." : "解锁工作台"}
        </button>
      </form>
    </div>
  );
};
