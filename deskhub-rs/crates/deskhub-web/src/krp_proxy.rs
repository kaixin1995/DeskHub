//! KuKu Remote (`frame_ws`) 同源双向 WebSocket 代理（零 SSRF）。
//! - 严格校验浏览器 Web 会话鉴权；
//! - 仅连接由本进程 `DeskHubRuntime::krp_frame_ws_port()` 返回的内部回环端口，绝不信任客户端传参；
//! - 向本地 `127.0.0.1:<port>/frame-ws` 发送受信任 `Origin: http://tauri.localhost` 并零拷贝双向转发全部 Text/Binary 帧。

use std::sync::Arc;

use axum::extract::ws::{Message as AxumMsg, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::WebAppState;

pub async fn handle_krp_frame_ws_proxy(browser_ws: WebSocket, state: Arc<WebAppState>) {
    let Some(port) = state.runtime.krp_frame_ws_port() else {
        tracing::warn!("KRP frame_ws proxy rejected: no active local frame_ws listener");
        return;
    };
    let upstream_url = format!("ws://127.0.0.1:{port}/frame-ws");
    let Ok(mut req) = upstream_url.into_client_request() else {
        return;
    };
    req.headers_mut()
        .insert("Origin", HeaderValue::from_static("http://tauri.localhost"));

    let upstream_ws = match connect_async(req).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            tracing::warn!(port, error = %e, "Failed to connect local KRP frame_ws upstream");
            return;
        }
    };

    let (mut browser_tx, mut browser_rx) = browser_ws.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_ws.split();

    let browser_to_upstream = async {
        while let Some(Ok(msg)) = browser_rx.next().await {
            let mapped = match msg {
                AxumMsg::Text(t) => TungMsg::Text(t.to_string().into()),
                AxumMsg::Binary(b) => TungMsg::Binary(b),
                AxumMsg::Ping(p) => TungMsg::Ping(p),
                AxumMsg::Pong(p) => TungMsg::Pong(p),
                AxumMsg::Close(_) => {
                    let _ = upstream_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            };
            if upstream_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    let upstream_to_browser = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungMsg::Text(t) => AxumMsg::Text(t.to_string().into()),
                TungMsg::Binary(b) => AxumMsg::Binary(b),
                TungMsg::Ping(p) => AxumMsg::Ping(p),
                TungMsg::Pong(p) => AxumMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = browser_tx.send(AxumMsg::Close(None)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if browser_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = browser_to_upstream => {}
        _ = upstream_to_browser => {}
    }
}
