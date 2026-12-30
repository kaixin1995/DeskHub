/// <reference types="vite/client" />
import React, { useEffect, useState } from "react";
import ReactDOM from "react-dom/client";
import "./styles.css";
import { App } from "./App";
import { WebLoginScreen } from "./web/WebLoginScreen";
import {
  connectWebEventSocket,
  disconnectWebEventSocket,
  installWebTauriBridge,
  probeWebServerAuthStatus,
  setWebUnauthorizedHandler,
  type WebAuthStatus,
} from "./web/webBridge";

class AppErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null }
> {
  constructor(props: { children: React.ReactNode }) {
    super(props);
    this.state = { error: null };
  }

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error) {
      return (
        <div className="w-screen h-screen flex flex-col items-center justify-center gap-3 p-6 bg-[#0a0a0c] text-[#f4f4f5] text-xs">
          <div className="text-sm font-semibold text-rose-400">页面渲染发生异常</div>
          <pre className="max-w-xl max-h-48 overflow-auto p-3 rounded-lg bg-[#16161a] border border-white/15 font-mono text-[11px] whitespace-pre-wrap break-all">
            {this.state.error.message}
          </pre>
          <button
            onClick={() => window.location.reload()}
            className="px-4 py-1.5 rounded-lg bg-sky-600 hover:bg-sky-500 text-white font-medium"
          >
            重新加载窗口
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

const WebWorkbenchGate: React.FC<{ initialAuth: WebAuthStatus }> = ({ initialAuth }) => {
  const [auth, setAuth] = useState<WebAuthStatus>(initialAuth);

  useEffect(() => {
    setWebUnauthorizedHandler(() => {
      setAuth((prev) => ({ ...prev, authenticated: false }));
    });
    return () => {
      setWebUnauthorizedHandler(null);
      disconnectWebEventSocket();
    };
  }, []);

  useEffect(() => {
    if (auth.authenticated) {
      connectWebEventSocket();
    } else {
      disconnectWebEventSocket();
    }
  }, [auth.authenticated]);

  if (!auth.authenticated) {
    return (
      <WebLoginScreen
        version={auth.version}
        hasPassword={auth.hasPassword}
        onAuthenticated={() => setAuth((prev) => ({ ...prev, authenticated: true }))}
      />
    );
  }

  return <App />;
};

async function bootstrap() {
  let webAuth: WebAuthStatus | null = null;

  if (!("__TAURI_INTERNALS__" in window)) {
    // 浏览器访问模式：先探测同源 DeskHub Web 后端 `/api/auth/status`
    webAuth = await probeWebServerAuthStatus();
    if (webAuth !== null) {
      installWebTauriBridge();
    } else if (import.meta.env.DEV) {
      // 仅在独立 `vite dev` 预览模式且无后端 Web 服务时回退模拟 IPC 桥（生产构建会被 Tree-Shake 移除）
      const { installDevTauriMockIfNeeded } = await import("./dev/mockTauriBridge");
      installDevTauriMockIfNeeded();
    }
  }

  ReactDOM.createRoot(document.getElementById("root")!).render(
    <React.StrictMode>
      <AppErrorBoundary>
        {webAuth !== null ? <WebWorkbenchGate initialAuth={webAuth} /> : <App />}
      </AppErrorBoundary>
    </React.StrictMode>
  );
}

void bootstrap();
