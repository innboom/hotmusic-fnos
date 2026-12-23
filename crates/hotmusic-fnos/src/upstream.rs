//! 飞牛官方音乐后端 (`/var/run/trim_music_upstream.socket`) 异步反向代理与扫库触发器。
//!
//! 在 Linux (fnOS) 上通过 Unix Domain Socket 直连上游 `trim-music`；
//! 同时支持 `tcp://127.0.0.1:PORT` 端点，便于跨平台集成测试与本地联调。

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub type HttpBody = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

#[derive(Clone, Debug)]
pub enum UpstreamEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(not(unix))]
    UnixUnsupported(PathBuf),
    Tcp(String),
}

impl UpstreamEndpoint {
    pub fn parse(spec: &str) -> Self {
        if let Some(addr) = spec.strip_prefix("tcp://") {
            Self::Tcp(addr.to_string())
        } else {
            #[cfg(unix)]
            {
                Self::Unix(PathBuf::from(spec))
            }
            #[cfg(not(unix))]
            {
                Self::UnixUnsupported(PathBuf::from(spec))
            }
        }
    }

    pub fn display(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::Unix(p) => p.to_string_lossy().to_string(),
            #[cfg(not(unix))]
            Self::UnixUnsupported(p) => p.to_string_lossy().to_string(),
            Self::Tcp(addr) => format!("tcp://{addr}"),
        }
    }

    pub fn is_reachable_file(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Unix(p) => p.exists(),
            #[cfg(not(unix))]
            Self::UnixUnsupported(_) => false,
            Self::Tcp(_) => true,
        }
    }
}

/// 进程内缓存最近一次来自飞牛已登录客户端的鉴权请求头（仅存内存，不落盘），
/// 供文件下载落盘后自动触发 `/music/api/v1/shared-library/scan` 使用。
#[derive(Default)]
pub struct UpstreamClient {
    endpoint: Option<UpstreamEndpoint>,
    recent_auth_headers: RwLock<HashMap<String, String>>,
    pending_scan: AtomicBool,
}

impl UpstreamClient {
    pub fn new(endpoint: Option<UpstreamEndpoint>) -> Self {
        Self {
            endpoint,
            recent_auth_headers: RwLock::new(HashMap::new()),
            pending_scan: AtomicBool::new(false),
        }
    }

    pub fn endpoint_display(&self) -> String {
        self.endpoint
            .as_ref()
            .map(|e| e.display())
            .unwrap_or_else(|| "未配置".to_string())
    }

    pub fn has_upstream(&self) -> bool {
        self.endpoint
            .as_ref()
            .is_some_and(|e| e.is_reachable_file())
    }

    /// 记录飞牛前端发来的会话鉴权头（`cookie`、`authorization`、`x-trim-music-temp-token`、`authx`）。
    pub fn capture_auth_headers(&self, headers: &hyper::HeaderMap) {
        let mut captured = HashMap::new();
        for key in [
            "cookie",
            "authorization",
            "authx",
            "x-trim-music-temp-token",
            "x-trim-userid",
            "x-trim-token",
        ] {
            if let Some(val) = headers.get(key).and_then(|v| v.to_str().ok()) {
                if !val.trim().is_empty() {
                    captured.insert(key.to_string(), val.to_string());
                }
            }
        }
        let has_valid_auth = captured.contains_key("cookie")
            || captured.contains_key("authorization")
            || captured.contains_key("x-trim-music-temp-token")
            || captured.contains_key("authx");
        if has_valid_auth {
            *self.recent_auth_headers.write().unwrap() = captured;
        }
    }

    pub fn has_pending_scan(&self) -> bool {
        self.pending_scan.load(Ordering::Relaxed)
    }

    async fn open_sender(
        &self,
    ) -> Result<hyper::client::conn::http1::SendRequest<HttpBody>, String> {
        let Some(endpoint) = &self.endpoint else {
            return Err("未配置上游飞牛音乐 Socket".to_string());
        };
        match endpoint {
            #[cfg(unix)]
            UpstreamEndpoint::Unix(path) => {
                let stream = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::UnixStream::connect(path),
                )
                .await
                .map_err(|_| format!("连接上游 Socket 超时: {}", path.display()))?
                .map_err(|e| format!("连接上游 Socket 失败 ({}): {e}", path.display()))?;
                let io = TokioIo::new(stream);
                let (sender, conn) = hyper::client::conn::http1::handshake(io)
                    .await
                    .map_err(|e| format!("上游 HTTP 握手失败: {e}"))?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Ok(sender)
            }
            #[cfg(not(unix))]
            UpstreamEndpoint::UnixUnsupported(path) => Err(format!(
                "当前平台不支持 Unix Socket: {}",
                path.display()
            )),
            UpstreamEndpoint::Tcp(addr) => {
                let stream =
                    tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
                        .await
                        .map_err(|_| format!("连接上游 TCP 超时: {addr}"))?
                        .map_err(|e| format!("连接上游 TCP 失败 ({addr}): {e}"))?;
                let io = TokioIo::new(stream);
                let (sender, conn) = hyper::client::conn::http1::handshake(io)
                    .await
                    .map_err(|e| format!("上游 HTTP 握手失败: {e}"))?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Ok(sender)
            }
        }
    }

    /// 向上游发送 GET/POST JSON 查询并读取完整 JSON 响应（用于搜索合并与扫库）。
    pub async fn request_json(
        &self,
        method: Method,
        path_and_query: &str,
        incoming_headers: Option<&hyper::HeaderMap>,
        json_body: Option<&Value>,
    ) -> Result<(StatusCode, hyper::HeaderMap, Value), String> {
        let mut sender = self.open_sender().await?;
        let body_bytes = match json_body {
            Some(v) => serde_json::to_vec(v).unwrap_or_default(),
            None => Vec::new(),
        };

        let mut builder = Request::builder().method(method).uri(path_and_query);
        if let Some(hdrs) = incoming_headers {
            copy_request_headers(hdrs, builder.headers_mut().unwrap());
        } else {
            builder = builder.header("host", "localhost");
        }
        if json_body.is_some() {
            builder = builder
                .header("content-type", "application/json")
                .header("content-length", body_bytes.len().to_string());
        }

        let req = builder
            .body(Full::new(Bytes::from(body_bytes)).boxed_unsync())
            .map_err(|e| format!("构造上游请求失败: {e}"))?;

        let resp = tokio::time::timeout(Duration::from_secs(12), sender.send_request(req))
            .await
            .map_err(|_| "等待上游飞牛音乐响应超时".to_string())?
            .map_err(|e| format!("请求上游飞牛音乐失败: {e}"))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let collected = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("读取上游响应失败: {e}"))?
            .to_bytes();
        let parsed = serde_json::from_slice::<Value>(&collected)
            .map_err(|e| format!("上游返回的不是有效 JSON: {e}"))?;
        Ok((status, headers, parsed))
    }

    /// 完整流式透明转发请求与响应（含本地音乐大文件流、Range 请求等）。
    pub async fn forward_streaming(&self, req: Request<Incoming>) -> Response<HttpBody> {
        let mut sender = match self.open_sender().await {
            Ok(s) => s,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("上游飞牛音乐暂不可达: {err}"),
                );
            }
        };

        let (parts, incoming_body) = req.into_parts();
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");

        let mut builder = Request::builder()
            .method(parts.method)
            .uri(path_and_query);
        copy_request_headers(&parts.headers, builder.headers_mut().unwrap());
        if let Some(cl) = parts.headers.get("content-length") {
            builder = builder.header("content-length", cl);
        }

        // 流式转发请求体
        let (tx, rx) = mpsc::channel::<Bytes>(8);
        tokio::spawn(async move {
            let mut body = incoming_body;
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            if tx.send(data).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let req_stream = stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rx))
        });

        let upstream_req = match builder.body(StreamBody::new(req_stream).boxed_unsync()) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };

        let upstream_resp = match sender.send_request(upstream_req).await {
            Ok(r) => r,
            Err(e) => {
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("转发至官方飞牛音乐失败: {e}"),
                )
            }
        };

        let (resp_parts, resp_body) = upstream_resp.into_parts();
        let mut out_builder = Response::builder().status(resp_parts.status);
        copy_response_headers(&resp_parts.headers, out_builder.headers_mut().unwrap(), false);

        let (rtx, rrx) = mpsc::channel::<Bytes>(16);
        tokio::spawn(async move {
            let mut body = resp_body;
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            if rtx.send(data).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let out_stream = stream::unfold(rrx, |mut rrx| async move {
            rrx.recv()
                .await
                .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rrx))
        });
        out_builder
            .body(StreamBody::new(out_stream).boxed_unsync())
            .unwrap()
    }

    /// 转发已预读完小体积请求体的 HTTP 请求至上游官方服务（用于检查完 POST JSON 后发现非在线曲目时无损透传）。
    pub async fn forward_buffered(
        &self,
        parts: hyper::http::request::Parts,
        body_bytes: Bytes,
    ) -> Response<HttpBody> {
        let mut sender = match self.open_sender().await {
            Ok(s) => s,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("上游飞牛音乐暂不可达: {err}"),
                );
            }
        };
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");
        let mut builder = Request::builder()
            .method(parts.method)
            .uri(path_and_query);
        copy_request_headers(&parts.headers, builder.headers_mut().unwrap());
        builder = builder.header("content-length", body_bytes.len().to_string());

        let upstream_req = match builder.body(Full::new(body_bytes).boxed_unsync()) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        let upstream_resp = match sender.send_request(upstream_req).await {
            Ok(r) => r,
            Err(e) => {
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("转发至官方飞牛音乐失败: {e}"),
                )
            }
        };
        let (resp_parts, resp_body) = upstream_resp.into_parts();
        let mut out_builder = Response::builder().status(resp_parts.status);
        copy_response_headers(&resp_parts.headers, out_builder.headers_mut().unwrap(), false);

        let (rtx, rrx) = mpsc::channel::<Bytes>(16);
        tokio::spawn(async move {
            let mut body = resp_body;
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            if rtx.send(data).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let out_stream = stream::unfold(rrx, |mut rrx| async move {
            rrx.recv()
                .await
                .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rrx))
        });
        out_builder
            .body(StreamBody::new(out_stream).boxed_unsync())
            .unwrap()
    }

    /// 尝试通知官方飞牛音乐重新扫描共享曲库，以便新下载的无损歌曲立即可见。
    /// 优先调用无参增量全库扫描 `/music/api/v1/shared-library/scan-all`，并回退 `/shared-library/scan`；
    /// 若当前暂无客户端鉴权头，标记 `pending_scan`，在下次收到飞牛客户端请求时自动补偿执行。
    pub async fn trigger_library_scan(&self) -> Result<(), String> {
        if !self.has_upstream() {
            return Err("上游 Socket 未连接".into());
        }
        let saved_headers = self.recent_auth_headers.read().unwrap().clone();
        if saved_headers.is_empty() {
            self.pending_scan.store(true, Ordering::Relaxed);
            return Err("等待飞牛音乐客户端会话鉴权后自动补偿扫库".into());
        }
        let mut hdr_map = hyper::HeaderMap::new();
        hdr_map.insert("host", HeaderValue::from_static("localhost"));
        for (k, v) in saved_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                hdr_map.insert(name, val);
            }
        }
        let body = json!({});
        for scan_path in [
            "/music/api/v1/shared-library/scan-all",
            "/music/api/v1/shared-library/scan",
        ] {
            if let Ok((status, _, resp_json)) = self
                .request_json(Method::POST, scan_path, Some(&hdr_map), Some(&body))
                .await
            {
                let code_ok = resp_json
                    .get("code")
                    .and_then(Value::as_i64)
                    .map_or(status.is_success(), |c| c == 0);
                if status.is_success() && code_ok {
                    self.pending_scan.store(false, Ordering::Relaxed);
                    log::info!("已触发飞牛音乐曲库增量扫描 ({scan_path})");
                    return Ok(());
                }
            }
        }
        self.pending_scan.store(true, Ordering::Relaxed);
        Err("扫库请求暂未通过鉴权，将在下次打开飞牛音乐时自动补偿扫库".into())
    }
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

pub fn copy_request_headers(src: &hyper::HeaderMap, dst: &mut hyper::HeaderMap) {
    let mut has_host = false;
    for (k, v) in src.iter() {
        let name = k.as_str();
        if is_hop_by_hop(name) || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        // 请求 JSON 合并时禁止 gzip 压缩，方便直接解析上游搜索 JSON
        if name.eq_ignore_ascii_case("accept-encoding") {
            continue;
        }
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        dst.append(k.clone(), v.clone());
    }
    if !has_host {
        dst.insert("host", HeaderValue::from_static("localhost"));
    }
}

pub fn copy_response_headers(
    src: &hyper::HeaderMap,
    dst: &mut hyper::HeaderMap,
    strip_length: bool,
) {
    for (k, v) in src.iter() {
        let name = k.as_str();
        if is_hop_by_hop(name) {
            continue;
        }
        if strip_length
            && (name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("content-encoding"))
        {
            continue;
        }
        dst.append(k.clone(), v.clone());
    }
}

pub fn json_ok(value: Value) -> Response<HttpBody> {
    json_status(StatusCode::OK, value)
}

pub fn json_status(status: StatusCode, value: Value) -> Response<HttpBody> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(bytes)).boxed_unsync())
        .unwrap()
}

pub fn json_error(status: StatusCode, msg: &str) -> Response<HttpBody> {
    json_status(
        status,
        json!({
            "code": -1,
            "msg": msg,
            "error": msg,
            "data": Value::Null,
        }),
    )
}
