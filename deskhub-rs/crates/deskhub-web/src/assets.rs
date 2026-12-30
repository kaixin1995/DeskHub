//! 单文件内嵌静态前端资源托管（构建期 Gzip 压缩嵌入，支持零额外文件随 `DeskHub.exe` 直接提供 Web 工作台）。

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use flate2::read::GzDecoder;

#[derive(Debug, Clone, Copy)]
pub struct EmbeddedAsset {
    /// 标准化 URL 路径，以 `/` 开头（如 `/index.html`、`/assets/index-xxx.js`）。
    pub path: &'static str,
    pub content_type: &'static str,
    /// 构建期 Gzip 压缩后的原始字节。
    pub gzip_bytes: &'static [u8],
}

#[derive(Clone, Default)]
pub struct EmbeddedWebAssets {
    by_path: Arc<HashMap<&'static str, EmbeddedAsset>>,
}

impl EmbeddedWebAssets {
    pub fn from_slice(items: &'static [EmbeddedAsset]) -> Self {
        let mut map = HashMap::with_capacity(items.len());
        for &item in items {
            map.insert(item.path, item);
        }
        Self {
            by_path: Arc::new(map),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }

    pub fn serve(&self, req_path: &str, req_headers: &HeaderMap) -> Response {
        let normalized = if req_path.is_empty() || req_path == "/" {
            "/index.html"
        } else {
            req_path
        };

        let asset = self.by_path.get(normalized).copied().or_else(|| {
            // 对 SPA 前端路由（如 `/detached`）回退至 `index.html`，静态文件 404 不误回退
            if !normalized.starts_with("/api/") && !normalized.contains('.') {
                self.by_path.get("/index.html").copied()
            } else {
                None
            }
        });

        let Some(asset) = asset else {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Body::from("Not Found"))
                .unwrap();
        };

        let accepts_gzip = req_headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));

        let is_immutable_asset = asset.path.starts_with("/assets/");
        let cache_ctl = if is_immutable_asset {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache, no-store, must-revalidate"
        };

        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, asset.content_type)
            .header(header::CACHE_CONTROL, cache_ctl)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::X_FRAME_OPTIONS, "SAMEORIGIN")
            .header(header::REFERRER_POLICY, "same-origin")
            .header(header::VARY, "Accept-Encoding");

        if accepts_gzip {
            builder = builder.header(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            builder.body(Body::from(asset.gzip_bytes)).unwrap()
        } else {
            let mut decoded = Vec::with_capacity(asset.gzip_bytes.len() * 3);
            let mut gz = GzDecoder::new(asset.gzip_bytes);
            if gz.read_to_end(&mut decoded).is_ok() {
                builder.body(Body::from(decoded)).unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("Asset decode error"))
                    .unwrap()
            }
        }
    }
}
