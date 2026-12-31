//! 飞牛音乐 (`trim.music`) Socket 协议拦截与在线音源融合处理器。

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use hotdownloader_core::playback;
use hotdownloader_core::task::contract::TaskStatus;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

use crate::recommend::{
    build_fnmusic_playlist_record, build_fnmusic_playlist_track_vo, is_virtual_playlist_guid,
    platform_cn_name, today_date_cn, DAILY_PLAYLIST_GUID, DOWNLOAD_PLAYLIST_GUID,
};
use crate::registry::{
    build_fnmusic_lyric_list_payload, build_fnmusic_metadata_payload, build_fnmusic_track_vo,
    normalize_online_guid, now_secs, OnlineTrackEntry,
};
use crate::runtime::{AppRuntime, OnlineSearchWindow};
use crate::upstream::{copy_response_headers, json_error, json_ok, json_status, HttpBody};

const APP_ICON_PNG: &[u8] = include_bytes!("../../../fpk/ICON_256.PNG");

// 1x1 透明 PNG 兜底封面，防止无封面曲目触发客户端破损图标
const FALLBACK_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn parse_query_map(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    map
}

fn extract_guid_from_query_or_tail(
    params: &HashMap<String, String>,
    tail: Option<&str>,
) -> Option<String> {
    if let Some(t) = tail {
        if let Some(g) = normalize_online_guid(t) {
            return Some(g);
        }
    }
    for key in ["guid", "trackGUID", "trackGuid", "coverId", "id", "trackId"] {
        if let Some(val) = params.get(key) {
            if let Some(g) = normalize_online_guid(val) {
                return Some(g);
            }
        }
    }
    None
}

fn extract_guid_from_json(body: &Value) -> Option<String> {
    for key in ["guid", "trackGUID", "trackGuid", "coverId", "id", "trackId"] {
        if let Some(val) = body.get(key).and_then(|v| v.as_str()) {
            if let Some(g) = normalize_online_guid(val) {
                return Some(g);
            }
        }
    }
    None
}

async fn buffer_small_body(req: Request<Incoming>) -> Result<(hyper::http::request::Parts, Bytes), Response<HttpBody>> {
    let (parts, body) = req.into_parts();
    let limited = Limited::new(body, 512 * 1024);
    match limited.collect().await {
        Ok(collected) => Ok((parts, collected.to_bytes())),
        Err(e) => Err(json_error(
            StatusCode::BAD_REQUEST,
            &format!("读取请求体失败: {e}"),
        )),
    }
}

pub async fn handle_proxy_request(
    req: Request<Incoming>,
    runtime: Arc<AppRuntime>,
) -> Result<Response<HttpBody>, Infallible> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    // 1. 扩展自身健康与身份探针
    if path == "/_ext/livez" {
        return Ok(json_ok(json!({
            "service": "hotmusic-fnos",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "status": "ok",
        })));
    }
    if path == "/_ext/healthz" {
        return Ok(json_ok(json!({
            "service": "hotmusic-fnos",
            "status": "ok",
            "upstream": runtime.upstream.has_upstream(),
        })));
    }

    // 记录已登录飞牛客户端的会话头，供下载完成后自动触发曲库扫描（若有挂起待扫库任务则顺手补偿触发）
    if path.starts_with("/music/api/v1/") {
        runtime.upstream.capture_auth_headers(req.headers());
        if runtime.upstream.has_pending_scan() {
            let up = runtime.upstream.clone();
            tokio::spawn(async move {
                let _ = up.trigger_library_scan().await;
            });
        }
    }

    // 2. 单曲搜索融合：本地曲库结果在前，HotDownloader 四大官方音源结果在后
    if method == Method::GET
        && (path == "/music/api/v1/search/track" || path.starts_with("/music/api/v1/search/track/"))
    {
        return Ok(handle_search_track(req, &runtime).await);
    }

    // 3. 曲目元数据与音频规格
    if method == Method::GET
        && (path == "/music/api/v1/track/metadata"
            || path.starts_with("/music/api/v1/track/metadata/")
            || path == "/music/api/v1/track/audio-info")
    {
        let params = parse_query_map(req.uri().query());
        let tail = path.strip_prefix("/music/api/v1/track/metadata/");
        if let Some(guid) = extract_guid_from_query_or_tail(&params, tail) {
            if let Some(entry) = runtime.registry.get(&guid) {
                return Ok(json_ok(build_fnmusic_metadata_payload(&entry)));
            }
        }
        return Ok(runtime.upstream.forward_streaming(req).await);
    }

    // 4. 歌词接口组（lyric/list, track/lyrics, detail/lyrics）
    if method == Method::GET
        && (path == "/music/api/v1/lyric/list"
            || path.starts_with("/music/api/v1/lyric/list/")
            || path == "/music/api/v1/track/lyrics"
            || path.starts_with("/music/api/v1/track/lyrics/")
            || path.starts_with("/music/api/v1/detail/lyrics/"))
    {
        let params = parse_query_map(req.uri().query());
        let tail = path
            .strip_prefix("/music/api/v1/lyric/list/")
            .or_else(|| path.strip_prefix("/music/api/v1/track/lyrics/"))
            .or_else(|| path.strip_prefix("/music/api/v1/detail/lyrics/"));
        if let Some(guid) = extract_guid_from_query_or_tail(&params, tail) {
            if let Some(entry) = runtime.registry.get(&guid) {
                let lyric = runtime.resolve_lyrics(&entry).await;
                if path.starts_with("/music/api/v1/lyric/list") {
                    return Ok(json_ok(build_fnmusic_lyric_list_payload(&entry.guid, &lyric)));
                } else {
                    return Ok(json_ok(json!({
                        "code": 0,
                        "msg": "ok",
                        "data": {
                            "guid": entry.guid,
                            "lyric": lyric,
                        }
                    })));
                }
            }
        }
        return Ok(runtime.upstream.forward_streaming(req).await);
    }

    // 5. 封面图片代理（支持在线曲目封面 + 每日推荐/下载投递虚拟歌单封面）
    if matches!(method, Method::GET | Method::HEAD)
        && (path == "/music/api/v1/static/cover" || path.starts_with("/music/api/v1/static/cover/"))
    {
        let params = parse_query_map(req.uri().query());
        let tail = path.strip_prefix("/music/api/v1/static/cover/");
        let raw_cover_id = tail
            .map(str::to_string)
            .or_else(|| {
                ["coverId", "guid", "id", "trackGUID", "trackGuid"]
                    .iter()
                    .find_map(|k| params.get(*k).cloned())
            })
            .unwrap_or_default();

        if is_virtual_playlist_guid(&raw_cover_id) {
            return Ok(serve_virtual_playlist_cover(&method, &raw_cover_id, &runtime).await);
        }

        if let Some(guid) = extract_guid_from_query_or_tail(&params, tail) {
            if let Some(entry) = runtime.registry.get(&guid) {
                let (ct, data) = runtime
                    .resolve_cover_bytes(&entry)
                    .await
                    .unwrap_or_else(|| ("image/png".to_string(), Bytes::from_static(FALLBACK_PNG)));
                let body = if method == Method::HEAD {
                    Bytes::new()
                } else {
                    data.clone()
                };
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", ct)
                    .header("content-length", data.len().to_string())
                    .header("cache-control", "public, max-age=86400")
                    .body(Full::new(body).boxed_unsync())
                    .unwrap();
                return Ok(resp);
            }
        }
        return Ok(runtime.upstream.forward_streaming(req).await);
    }

    // 6. 在线播放转码握手（心跳与准备）
    if matches!(method, Method::GET | Method::POST)
        && (path == "/music/api/v1/track/transcode"
            || path == "/music/api/v1/track/transcode/heartbeat"
            || path == "/music/api/v1/track/transcode/quit")
    {
        return Ok(handle_track_transcode(req, &runtime, &path).await);
    }

    // 7. HLS 播放兼容包装（供部分移动端/Web 播放器请求 .m3u8 时引导至音频流）
    if matches!(method, Method::GET | Method::HEAD) && path.starts_with("/music/api/v1/track/hls/") {
        let rest = path.trim_start_matches("/music/api/v1/track/hls/");
        let mut segments = rest.splitn(2, '/');
        let seg_guid = segments.next().unwrap_or("");
        let seg_file = segments.next().unwrap_or("");
        if let Some(guid) = normalize_online_guid(seg_guid) {
            if let Some(entry) = runtime.registry.get(&guid) {
                if seg_file == "preset.m3u8" {
                    let dur = entry.duration_s.max(300);
                    let m3u8 = format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{dur}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:{dur}.0,\n/music/api/v1/track/stream?guid={guid}\n#EXT-X-ENDLIST\n"
                    );
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/vnd.apple.mpegurl; charset=utf-8")
                        .header("cache-control", "no-store")
                        .body(Full::new(Bytes::from(m3u8)).boxed_unsync())
                        .unwrap());
                } else {
                    return Ok(serve_online_stream(&req, &runtime, &entry).await);
                }
            }
        }
        return Ok(runtime.upstream.forward_streaming(req).await);
    }

    // 8. 在线试听音频流（默认仅走临时流/缓存，不写入用户正式保存目录）
    if matches!(method, Method::GET | Method::HEAD)
        && (path == "/music/api/v1/track/stream" || path.starts_with("/music/api/v1/track/stream/"))
    {
        let params = parse_query_map(req.uri().query());
        let tail = path.strip_prefix("/music/api/v1/track/stream/");
        if let Some(guid) = extract_guid_from_query_or_tail(&params, tail) {
            if let Some(entry) = runtime.registry.get(&guid) {
                if runtime.env.get().save_on_play {
                    let rt = runtime.clone();
                    let entry_clone = entry.clone();
                    tokio::spawn(async move {
                        let _ = rt.enqueue_save_track(&entry_clone, None).await;
                    });
                }
                return Ok(serve_online_stream(&req, &runtime, &entry).await);
            }
        }
        return Ok(runtime.upstream.forward_streaming(req).await);
    }

    // 9. 手动点击「下载」触发落盘（保存到设定的保存目录 + 默认最高音质解密 + 交付给客户端）
    if path.starts_with("/music/api/v1/download/track/transcode/") {
        return Ok(handle_client_download(req, &runtime, &path).await);
    }

    // 10. 手动点击「收藏 ♥」触发落盘（保存到设定的保存目录 + 默认最高音质解密 + 合并收藏列表）
    if path == "/music/api/v1/favorite-track/create"
        || path == "/music/api/v1/favorite-track/delete"
        || path == "/music/api/v1/favorite-track/list"
    {
        return Ok(handle_favorite_track(req, &runtime, &path).await);
    }

    // 11. 歌单体系融合：
    //     - 注入「📅 每日推荐」歌单与「⬇ 下载无损到曲库」快捷投递歌单
    //     - 支持把在线歌曲添加进用户自建飞牛歌单（如 car）并持久化展示
    //     - 投递至「⬇ 下载无损到曲库」时立即触发单曲/批量无损解密落盘
    if method == Method::GET
        && (path == "/music/api/v1/playlist/list" || path.starts_with("/music/api/v1/playlist/list/"))
    {
        return Ok(handle_playlist_list(req, &runtime).await);
    }
    if method == Method::GET && path == "/music/api/v1/playlist/detail" {
        return Ok(handle_playlist_detail(req, &runtime).await);
    }
    if method == Method::GET && path == "/music/api/v1/playlist/batch-detail" {
        return Ok(handle_playlist_batch_detail(req, &runtime).await);
    }
    if method == Method::GET && path == "/music/api/v1/track/playlist-detail/list" {
        return Ok(handle_playlist_track_list(req, &runtime).await);
    }
    if method == Method::POST
        && (path == "/music/api/v1/playlist/add-track"
            || path.starts_with("/music/api/v1/playlist/add-track/"))
    {
        return Ok(handle_playlist_add_track(req, &runtime).await);
    }
    if method == Method::POST
        && (path == "/music/api/v1/playlist/remove-track"
            || path.starts_with("/music/api/v1/playlist/remove-track/"))
    {
        return Ok(handle_playlist_remove_track(req, &runtime).await);
    }

    // 12. 播放埋点上报：遇到在线伪装 GUID 时平滑返回成功，避免上游报错
    if method == Method::POST && path == "/music/api/v1/event/report" {
        let (parts, body_bytes) = match buffer_small_body(req).await {
            Ok(v) => v,
            Err(resp) => return Ok(resp),
        };
        let body_text = String::from_utf8_lossy(&body_bytes);
        if body_text.contains(crate::registry::GUID_MAGIC_PREFIX)
            || body_text.contains(DAILY_PLAYLIST_GUID)
            || body_text.contains(DOWNLOAD_PLAYLIST_GUID)
        {
            return Ok(json_ok(json!({ "code": 0, "msg": "ok", "data": Value::Null })));
        }
        return Ok(runtime.upstream.forward_buffered(parts, body_bytes).await);
    }

    // 13. 其余所有官方本地曲库接口：100% 原样流式透传
    Ok(runtime.upstream.forward_streaming(req).await)
}

/// 从无分页参数的飞牛网页版搜索词末尾解析可选快捷翻页语法（如 `甘心情愿 @2` -> `("甘心情愿", Some(2))`）。
fn split_web_virtual_page(raw_keyword: &str) -> (String, Option<usize>) {
    let trimmed = raw_keyword.trim();
    if let Some((head, tail)) = trimmed.rsplit_once('@') {
        let kw = head.trim();
        let page_str = tail.trim();
        if !kw.is_empty()
            && !page_str.is_empty()
            && head.ends_with(char::is_whitespace)
            && page_str.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(p) = page_str.parse::<usize>() {
                if (1..=50).contains(&p) {
                    return (kw.to_string(), Some(p));
                }
            }
        }
    }
    (trimmed.to_string(), None)
}

async fn handle_search_track(req: Request<Incoming>, runtime: &Arc<AppRuntime>) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let raw_keyword = ["keyword", "q", "key", "word", "query"]
        .iter()
        .find_map(|k| params.get(*k))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let settings = runtime.env.get();
    let has_explicit_paging = params.contains_key("page") || params.contains_key("size");
    let (keyword, virtual_web_page) = if has_explicit_paging {
        (raw_keyword, None)
    } else {
        split_web_virtual_page(&raw_keyword)
    };

    let page: usize = if has_explicit_paging {
        params
            .get("page")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1)
            .max(1)
    } else {
        virtual_web_page.unwrap_or(1)
    };
    let raw_size: Option<i64> = params.get("size").and_then(|s| s.parse().ok());
    let size: usize = match raw_size {
        Some(s) if s <= 0 => (settings.feiniu_search_result_limit as usize).clamp(15, 300),
        Some(s) => (s as usize).clamp(1, 300),
        None if has_explicit_paging => 50,
        // 飞牛音乐网页版单曲搜索不带 page/size 且官方前端无翻页器，按用户设定的单次上限聚合填充
        None => (settings.feiniu_search_result_limit as usize).clamp(15, 300),
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/music/api/v1/search/track");

    // 若用户在飞牛网页版使用 `关键词 @2` 快捷翻到第 2+ 页，使用真实关键词请求上游本地结果以便精确计算本地段偏移
    let upstream_pq_owned;
    let upstream_pq = if virtual_web_page.is_some() {
        let encoded_kw: String = url::form_urlencoded::byte_serialize(keyword.as_bytes()).collect();
        upstream_pq_owned = format!("/music/api/v1/search/track?q={encoded_kw}");
        upstream_pq_owned.as_str()
    } else {
        path_and_query
    };

    // 若上游飞牛音乐已连接，先请求本地结果；若单测/离线模式无上游，则以空本地列表起步
    let (status, upstream_headers, mut upstream_json) = if runtime.upstream.has_upstream() {
        match runtime
            .upstream
            .request_json(Method::GET, upstream_pq, Some(req.headers()), None)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                log::warn!("上游搜索请求失败，仅返回在线结果: {e}");
                (
                    StatusCode::OK,
                    hyper::HeaderMap::new(),
                    json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
                )
            }
        }
    } else {
        (
            StatusCode::OK,
            hyper::HeaderMap::new(),
            json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
        )
    };

    if status != StatusCode::OK
        || upstream_json.get("code").and_then(|c| c.as_i64()) != Some(0)
        || keyword.is_empty()
    {
        let mut resp = json_status(status, upstream_json);
        copy_response_headers(&upstream_headers, resp.headers_mut(), true);
        return resp;
    }

    if !upstream_json["data"].is_object() {
        upstream_json["data"] = json!({ "list": [], "total": 0 });
    }

    // 提取官方本地结果数组（兼容 list / items / tracks）
    let mut local_list: Vec<Value> = upstream_json["data"]["list"]
        .as_array()
        .or_else(|| upstream_json["data"]["items"].as_array())
        .or_else(|| upstream_json["data"]["tracks"].as_array())
        .cloned()
        .unwrap_or_default();

    let original_total = upstream_json["data"]["total"]
        .as_u64()
        .map(|n| n as usize)
        .unwrap_or(local_list.len());

    // 处理飞牛官方越界页重复返回第 1 页与忽略 size 全量返回的特性
    let global_start = (page - 1).saturating_mul(size);
    let global_end = global_start.saturating_add(size);
    if global_start >= original_total {
        local_list.clear();
    } else if local_list.len() > size || (page > 1 && local_list.len() == original_total) {
        let end = global_end.min(local_list.len());
        local_list = local_list[global_start..end].to_vec();
    } else {
        let max_local_in_page = original_total.saturating_sub(global_start).min(size);
        if local_list.len() > max_local_in_page {
            local_list.truncate(max_local_in_page);
        }
    }

    // 本地优先全局布局：[本地 0..original_total) [在线 original_total..original_total+loaded_total)
    let remaining_slots = size.saturating_sub(local_list.len());
    let online_start = global_start.saturating_sub(original_total);
    let allow_deep = if has_explicit_paging {
        settings.feiniu_search_deep_page
    } else {
        true
    };

    let online_win = if remaining_slots > 0 {
        runtime
            .search_online_window(&keyword, None, online_start, remaining_slots, allow_deep, false)
            .await
            .unwrap_or(OnlineSearchWindow {
                tracks: Vec::new(),
                loaded_total: 0,
                has_more: false,
                upstream_total_hint: None,
            })
    } else if has_explicit_paging {
        // 本页被本地曲库占满时，预探测首屏在线池以使 data.total > page * size，保证支持翻页的客户端允许继续翻到在线页
        runtime
            .search_online_window(&keyword, None, 0, 1, false, false)
            .await
            .map(|mut w| {
                w.tracks.clear();
                w
            })
            .unwrap_or(OnlineSearchWindow {
                tracks: Vec::new(),
                loaded_total: 0,
                has_more: false,
                upstream_total_hint: None,
            })
    } else {
        OnlineSearchWindow {
            tracks: Vec::new(),
            loaded_total: 0,
            has_more: false,
            upstream_total_hint: None,
        }
    };

    let online_vos: Vec<Value> = online_win
        .tracks
        .iter()
        .map(|entry| build_fnmusic_track_vo(entry, settings.show_source_prefix))
        .collect();

    local_list.extend(online_vos);

    let new_total = if has_explicit_paging {
        let mut t = original_total + online_win.loaded_total;
        if online_win.has_more && t <= global_end {
            t = global_end + size;
        }
        t
    } else {
        // 飞牛网页版单曲搜索不发第 2 页请求，将 total 与本次实际交付条数对齐，避免顶部角标与实际列表条数不一致
        local_list.len()
    };

    upstream_json["data"]["list"] = Value::Array(local_list);
    upstream_json["data"]["total"] = json!(new_total);

    let mut resp = json_ok(upstream_json);
    copy_response_headers(&upstream_headers, resp.headers_mut(), true);
    resp
}

async fn handle_track_transcode(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
    path: &str,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let (parts, body_bytes) = match buffer_small_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let guid = extract_guid_from_query_or_tail(&params, None)
        .or_else(|| extract_guid_from_json(&body_json));

    if let Some(g) = guid {
        if let Some(entry) = runtime.registry.get(&g) {
            if path == "/music/api/v1/track/transcode" && runtime.env.get().save_on_play {
                let rt = runtime.clone();
                let entry_clone = entry.clone();
                tokio::spawn(async move {
                    let _ = rt.enqueue_save_track(&entry_clone, None).await;
                });
            }
            return json_ok(json!({
                "code": 0,
                "msg": "ok",
                "status": "success",
                "data": { "guid": g, "status": "ready" }
            }));
        }
    }
    runtime.upstream.forward_buffered(parts, body_bytes).await
}

async fn serve_online_stream(
    req: &Request<Incoming>,
    runtime: &Arc<AppRuntime>,
    entry: &OnlineTrackEntry,
) -> Response<HttpBody> {
    let is_head = req.method() == Method::HEAD;
    let range_hdr = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // 1. 如果该歌曲此前已被手动下载/收藏落盘，直接从本地无损原盘提供 Range 流
    if let Some(saved_path) = entry.saved_path.as_deref() {
        let p = Path::new(saved_path);
        if p.is_file() {
            return serve_local_file_with_range(p, range_hdr.as_deref(), is_head, None).await;
        }
    }

    // 2. 优先使用免落盘明文试听流直接流式透传（保留 Range 拖动能力，并校验上游真实 MIME 防止将 HTML/JSON 错误页或 m4a/flac 错标为 mp3）
    if let Ok(source) = runtime.resolve_casual_playback(entry).await {
        match playback::open_stream(&source, range_hdr.as_deref(), is_head).await {
            Ok(upstream) if matches!(upstream.status().as_u16(), 200 | 206 | 416) => {
                let raw_up_ct = upstream
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim();
                let base_up_ct = raw_up_ct
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let is_html_or_json_err = base_up_ct.starts_with("text/html")
                    || base_up_ct.starts_with("application/json")
                    || base_up_ct.starts_with("text/plain");

                if is_html_or_json_err {
                    runtime.invalidate_casual_playback_cache(&entry.guid);
                } else {
                    let effective_ct = if base_up_ct.starts_with("audio/") {
                        base_up_ct
                    } else {
                        source.content_type.clone()
                    };
                    let mut builder = Response::builder()
                        .status(upstream.status().as_u16())
                        .header("content-type", effective_ct)
                        .header("cache-control", "no-store")
                        .header("x-accel-buffering", "no");
                    for name in ["content-length", "content-range", "accept-ranges"] {
                        if let Some(val) = upstream.headers().get(name) {
                            builder = builder.header(name, val);
                        }
                    }
                    if is_head {
                        return builder.body(Full::new(Bytes::new()).boxed_unsync()).unwrap();
                    }
                    let (tx, rx) = mpsc::channel::<Bytes>(8);
                    tokio::spawn(async move {
                        let mut stream = upstream.bytes_stream();
                        while let Some(chunk_res) = stream.next().await {
                            match chunk_res {
                                Ok(chunk) => {
                                    if tx.send(chunk).await.is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    });
                    let frames = stream::unfold(rx, |mut rx| async move {
                        rx.recv()
                            .await
                            .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rx))
                    });
                    return builder
                        .body(StreamBody::new(frames).boxed_unsync())
                        .unwrap();
                }
            }
            _ => {
                runtime.invalidate_casual_playback_cache(&entry.guid);
            }
        }
    }

    // 3. 曲目仅提供加密容器（.mflac / .mgg）时，实时解密至临时 stream-cache/ 后供流（不污染正式目录）
    match runtime.decrypt_to_temp_cache(entry).await {
        Ok(temp_file) => {
            serve_local_file_with_range(&temp_file, range_hdr.as_deref(), is_head, None).await
        }
        Err(e) => json_error(
            StatusCode::BAD_GATEWAY,
            &format!("在线试听流解析失败: {e}"),
        ),
    }
}

async fn handle_client_download(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
    path: &str,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let is_head = req.method() == Method::HEAD;
    let range_hdr = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let (parts, body_bytes) = match buffer_small_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));

    if path.ends_with("/prepare") {
        let guid = extract_guid_from_query_or_tail(&params, None)
            .or_else(|| extract_guid_from_json(&body_json));
        if let Some(g) = guid {
            if let Some(entry) = runtime.registry.get(&g) {
                return match runtime.prepare_client_download(&entry).await {
                    Ok(download_id) => json_ok(json!({
                        "code": 0,
                        "msg": "",
                        "data": {
                            "status": "success",
                            "errno": "",
                            "errmsg": "",
                            "downloadId": download_id,
                        }
                    })),
                    Err(err) => json_ok(json!({
                        "code": 0,
                        "msg": "",
                        "data": {
                            "status": "failed",
                            "errno": "DOWNLOAD_ERR",
                            "errmsg": err,
                            "downloadId": "",
                        }
                    })),
                };
            }
        }
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    let lookup_id = params
        .get("downloadId")
        .or_else(|| params.get("guid"))
        .or_else(|| params.get("trackGUID"))
        .cloned()
        .or_else(|| {
            body_json["downloadId"]
                .as_str()
                .or_else(|| body_json["trackGUID"].as_str())
                .or_else(|| body_json["guid"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();

    let is_ours = lookup_id.starts_with("hotdl_") || normalize_online_guid(&lookup_id).is_some();
    if !is_ours {
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    let key = normalize_online_guid(&lookup_id).unwrap_or(lookup_id);

    if path.ends_with("/status") {
        if let Some((job, Some(task))) = runtime.find_client_download(&key) {
            let (state_word, percent, errmsg) = match task.status {
                TaskStatus::Waiting => ("waiting", 0, String::new()),
                TaskStatus::Downloading | TaskStatus::Paused => {
                    let pct = if task.file_size > 0 {
                        ((task.downloaded as f64 / task.file_size as f64) * 95.0).round() as u32
                    } else {
                        50
                    };
                    ("transcoding", pct.min(95), String::new())
                }
                TaskStatus::Processing => ("transcoding", 98, String::new()),
                TaskStatus::Completed => ("ready", 100, String::new()),
                TaskStatus::Error | TaskStatus::Interrupted => (
                    "failed",
                    0,
                    task.error_msg.unwrap_or_else(|| "下载失败".into()),
                ),
            };
            return json_ok(json!({
                "code": 0,
                "msg": "",
                "data": {
                    "status": state_word,
                    "errno": "",
                    "errmsg": errmsg,
                    "downloadId": job.download_id,
                    "percent": percent,
                }
            }));
        }
        return json_error(StatusCode::NOT_FOUND, "下载会话不存在或已过期");
    }

    if path.ends_with("/file") {
        if let Some((_, Some(task))) = runtime.find_client_download(&key) {
            let saved = task.file_path.as_deref().or(task.save_path.as_deref());
            if task.status == TaskStatus::Completed {
                if let Some(p_str) = saved {
                    let p = Path::new(p_str);
                    if p.is_file() {
                        let fname = p
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "music.flac".into());
                        return serve_local_file_with_range(
                            p,
                            range_hdr.as_deref(),
                            is_head,
                            Some(&fname),
                        )
                        .await;
                    }
                }
            }
        }
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "code": 404, "msg": "not ready", "data": Value::Null }),
        );
    }

    if path.ends_with("/delete") {
        runtime.remove_client_download(&key);
        return json_ok(json!({
            "code": 0,
            "msg": "",
            "data": { "downloadId": key, "deleted": true }
        }));
    }

    runtime.upstream.forward_buffered(parts, body_bytes).await
}

async fn handle_favorite_track(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
    path: &str,
) -> Response<HttpBody> {
    if path == "/music/api/v1/favorite-track/list" {
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/music/api/v1/favorite-track/list");
        let (status, hdrs, mut upstream_json) = if runtime.upstream.has_upstream() {
            match runtime
                .upstream
                .request_json(Method::GET, path_and_query, Some(req.headers()), None)
                .await
            {
                Ok(r) => r,
                Err(_) => (
                    StatusCode::OK,
                    hyper::HeaderMap::new(),
                    json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
                ),
            }
        } else {
            (
                StatusCode::OK,
                hyper::HeaderMap::new(),
                json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
            )
        };

        let fav_params = parse_query_map(req.uri().query());
        let fav_page: usize = fav_params
            .get("page")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1)
            .max(1);
        if status == StatusCode::OK && upstream_json["code"].as_i64() == Some(0) {
            let favs = runtime.registry.list_favorites();
            if !favs.is_empty() {
                if !upstream_json["data"].is_object() {
                    upstream_json["data"] = json!({ "list": [], "total": 0 });
                }
                let mut list = upstream_json["data"]["list"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if fav_page == 1 {
                    let show_prefix = runtime.env.get().show_source_prefix;
                    for entry in favs.iter().rev() {
                        list.insert(0, build_fnmusic_track_vo(entry, show_prefix));
                    }
                }
                let total = upstream_json["data"]["total"]
                    .as_u64()
                    .unwrap_or(0) as usize
                    + favs.len();
                upstream_json["data"]["list"] = Value::Array(list);
                upstream_json["data"]["total"] = json!(total);
            }
        }
        let mut resp = json_status(status, upstream_json);
        copy_response_headers(&hdrs, resp.headers_mut(), true);
        return resp;
    }

    let (parts, body_bytes) = match buffer_small_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    if let Some(guid) = extract_guid_from_json(&body_json) {
        let is_create = path.ends_with("/create");
        if let Some(entry) = runtime.registry.set_favorite(&guid, is_create) {
            if is_create && runtime.env.get().save_on_favorite {
                let rt = runtime.clone();
                tokio::spawn(async move {
                    if let Err(e) = rt.enqueue_save_track(&entry, None).await {
                        log::warn!("收藏触发自动保存失败 ({}): {e}", entry.title);
                    }
                });
            }
            return json_ok(json!({ "code": 0, "msg": "", "data": Value::Null }));
        }
    }

    runtime.upstream.forward_buffered(parts, body_bytes).await
}

pub fn content_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "ape" => "audio/x-ape",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn parse_byte_range(range_header: Option<&str>, total_len: u64) -> Option<(u64, u64)> {
    let raw = range_header?.trim();
    let spec = raw.strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 || total_len == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        Some((start, total_len - 1))
    } else {
        let start: u64 = start_s.parse().ok()?;
        if start >= total_len {
            return None;
        }
        let end = if end_s.is_empty() {
            total_len - 1
        } else {
            end_s.parse::<u64>().ok()?.min(total_len - 1)
        };
        if start <= end {
            Some((start, end))
        } else {
            None
        }
    }
}

pub async fn serve_local_file_with_range(
    path: &Path,
    range_header: Option<&str>,
    is_head: bool,
    attachment_name: Option<&str>,
) -> Response<HttpBody> {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "音频文件不存在"),
    };
    let total_len = meta.len();
    let ct = content_type_for_path(path);

    let (status, start, end) = if let Some(r_str) = range_header {
        if let Some((s, e)) = parse_byte_range(Some(r_str), total_len) {
            (StatusCode::PARTIAL_CONTENT, s, e)
        } else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("content-range", format!("bytes */{total_len}"))
                .body(Full::new(Bytes::new()).boxed_unsync())
                .unwrap();
        }
    } else if total_len > 0 {
        (StatusCode::OK, 0, total_len - 1)
    } else {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", ct)
            .header("content-length", "0")
            .body(Full::new(Bytes::new()).boxed_unsync())
            .unwrap();
    };

    let chunk_len = end - start + 1;
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", ct)
        .header("accept-ranges", "bytes")
        .header("content-length", chunk_len.to_string())
        .header("x-accel-buffering", "no");

    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header("content-range", format!("bytes {start}-{end}/{total_len}"));
    }
    if let Some(fname) = attachment_name {
        let ascii_fallback: String = fname
            .chars()
            .map(|c| if c.is_ascii_graphic() && c != '"' { c } else { '_' })
            .collect();
        let encoded: String = url::form_urlencoded::byte_serialize(fname.as_bytes()).collect();
        let encoded = encoded.replace('+', "%20");
        builder = builder.header(
            "content-disposition",
            format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}"),
        );
    }

    if is_head {
        return builder.body(Full::new(Bytes::new()).boxed_unsync()).unwrap();
    }

    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "无法打开音频文件"),
    };
    if start > 0 {
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "音频文件定位失败");
        }
    }

    let (tx, rx) = mpsc::channel::<Bytes>(8);
    tokio::spawn(async move {
        let mut remaining = chunk_len;
        let mut buf = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            match file.read(&mut buf[..to_read]).await {
                Ok(0) => break,
                Ok(n) => {
                    remaining -= n as u64;
                    if tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let frames = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rx))
    });
    builder
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap()
}

// =============================================================================
// 虚拟歌单（「📅 每日推荐」+「⬇ 下载无损到曲库」）与用户歌单在线曲目融合处理器
// =============================================================================

async fn serve_virtual_playlist_cover(
    method: &Method,
    playlist_guid: &str,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let first_entry = if playlist_guid.trim() == DAILY_PLAYLIST_GUID {
        if let Some(bundle) = runtime.playlists.get_cached_daily() {
            let settings = runtime.env.get();
            runtime
                .playlists
                .filter_daily_tracks(&bundle.day, &bundle.tracks)
                .into_iter()
                .find_map(|e| settings.filter_track_entry(e))
        } else {
            None
        }
    } else {
        runtime
            .playlists
            .get_playlist_track_guids(DOWNLOAD_PLAYLIST_GUID)
            .into_iter()
            .find_map(|g| runtime.registry.get(&g))
    };

    let (ct, data) = if let Some(entry) = first_entry {
        runtime
            .resolve_cover_bytes(&entry)
            .await
            .unwrap_or_else(|| ("image/png".to_string(), Bytes::from_static(APP_ICON_PNG)))
    } else {
        ("image/png".to_string(), Bytes::from_static(APP_ICON_PNG))
    };

    let body = if *method == Method::HEAD {
        Bytes::new()
    } else {
        data.clone()
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", ct)
        .header("content-length", data.len().to_string())
        .header("cache-control", "public, max-age=1800")
        .body(Full::new(body).boxed_unsync())
        .unwrap()
}

async fn build_daily_playlist_record_fast(runtime: &Arc<AppRuntime>) -> Value {
    let (today_ymd, mm_dd) = today_date_cn();
    let target_plat = runtime
        .active_daily_recommend_platform()
        .unwrap_or_default();
    let expect_login = !target_plat.is_empty();

    let bundle_opt = if target_plat.is_empty() {
        None
    } else if let Some(cached) = runtime.playlists.get_cached_daily() {
        let upgraded = expect_login && !cached.personalized;
        if cached.day == today_ymd
            && cached.resolved_platform == target_plat
            && !cached.tracks.is_empty()
            && !upgraded
        {
            Some(cached)
        } else {
            None
        }
    } else {
        None
    };

    let bundle_opt = match bundle_opt {
        Some(b) => Some(b),
        None if !target_plat.is_empty() => {
            let rt_bg = runtime.clone();
            let join = tokio::spawn(async move { rt_bg.get_or_fetch_daily_recommend(false).await });
            match tokio::time::timeout(std::time::Duration::from_millis(3500), join).await {
                Ok(Ok(Ok(b))) => Some(b),
                _ => None,
            }
        }
        None => None,
    };

    if let Some(bundle) = bundle_opt {
        let settings = runtime.env.get();
        let visible: Vec<_> = runtime
            .playlists
            .filter_daily_tracks(&bundle.day, &bundle.tracks)
            .into_iter()
            .filter_map(|e| settings.filter_track_entry(e))
            .collect();
        let plat_label = platform_cn_name(&bundle.resolved_platform);
        let name = format!("📅 每日推荐 · {plat_label} ({mm_dd})");
        let cover_id = visible
            .first()
            .map(|e| format!("track_{}", e.guid))
            .unwrap_or_else(|| DAILY_PLAYLIST_GUID.to_string());
        build_fnmusic_playlist_record(
            DAILY_PLAYLIST_GUID,
            &name,
            &bundle.source_label,
            &cover_id,
            visible.len(),
            bundle.updated_at,
        )
    } else {
        let plat_label = platform_cn_name(&target_plat);
        let name = format!("📅 每日推荐 · {plat_label} ({mm_dd})");
        build_fnmusic_playlist_record(
            DAILY_PLAYLIST_GUID,
            &name,
            "点击打开自动拉取今日推荐无损歌单（可在 HotMusic 设置中认证登录并切换推荐平台）",
            DAILY_PLAYLIST_GUID,
            0,
            now_secs(),
        )
    }
}

fn build_download_playlist_record(runtime: &Arc<AppRuntime>) -> Value {
    let guids = runtime
        .playlists
        .get_playlist_track_guids(DOWNLOAD_PLAYLIST_GUID);
    let entries: Vec<OnlineTrackEntry> = guids
        .iter()
        .filter_map(|g| runtime.registry.get(g))
        .collect();
    let cover_id = entries
        .first()
        .map(|e| format!("track_{}", e.guid))
        .unwrap_or_else(|| DOWNLOAD_PLAYLIST_GUID.to_string());
    let updated = entries
        .first()
        .map(|e| e.updated_at)
        .unwrap_or_else(now_secs);
    build_fnmusic_playlist_record(
        DOWNLOAD_PLAYLIST_GUID,
        "⬇ 下载无损到曲库",
        "在任意在线歌曲或批量操作中点击「添加到歌单 → ⬇ 下载无损到曲库」，即自动解密最高无损音质保存到飞牛曲库目录",
        &cover_id,
        entries.len(),
        updated,
    )
}

fn bump_official_playlist_counts(list: &mut [Value], runtime: &Arc<AppRuntime>) {
    for item in list.iter_mut() {
        if let Some(obj) = item.as_object_mut() {
            let pl_guid = obj
                .get("guid")
                .or_else(|| obj.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !pl_guid.is_empty() {
                let extra = runtime.playlists.extra_track_count(&pl_guid);
                if extra > 0 {
                    let cur = obj
                        .get("trackCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    obj.insert("trackCount".into(), json!(cur + extra));
                }
            }
        }
    }
}

async fn handle_playlist_list(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/music/api/v1/playlist/list");

    let (status, hdrs, mut upstream_json) = if runtime.upstream.has_upstream() {
        match runtime
            .upstream
            .request_json(Method::GET, path_and_query, Some(req.headers()), None)
            .await
        {
            Ok(r) => r,
            Err(_) => (
                StatusCode::OK,
                hyper::HeaderMap::new(),
                json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
            ),
        }
    } else {
        (
            StatusCode::OK,
            hyper::HeaderMap::new(),
            json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
        )
    };

    if status != StatusCode::OK || upstream_json["code"].as_i64() != Some(0) {
        let mut resp = json_status(status, upstream_json);
        copy_response_headers(&hdrs, resp.headers_mut(), true);
        return resp;
    }

    let settings = runtime.env.get();
    let mut head_playlists: Vec<Value> = Vec::new();
    if runtime.active_daily_recommend_platform().is_some() {
        head_playlists.push(build_daily_playlist_record_fast(runtime).await);
    }
    if settings.enable_download_playlist {
        head_playlists.push(build_download_playlist_record(runtime));
    }

    if !upstream_json["data"].is_object() {
        upstream_json["data"] = json!({ "list": [], "total": 0 });
    }

    let mut official_list: Vec<Value> = upstream_json["data"]["list"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    official_list.retain(|v| {
        let g = v["guid"].as_str().unwrap_or("");
        !is_virtual_playlist_guid(g)
    });
    bump_official_playlist_counts(&mut official_list, runtime);

    let orig_total = upstream_json["data"]["total"]
        .as_u64()
        .map(|n| n as usize)
        .unwrap_or(official_list.len());
    let added_head = head_playlists.len();
    head_playlists.extend(official_list);

    upstream_json["data"]["list"] = Value::Array(head_playlists);
    upstream_json["data"]["total"] = json!(orig_total + added_head);

    let mut resp = json_ok(upstream_json);
    copy_response_headers(&hdrs, resp.headers_mut(), true);
    resp
}

async fn handle_playlist_detail(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let guid = ["guid", "playlistGUID", "playlistGuid", "id"]
        .iter()
        .find_map(|k| params.get(*k))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    if guid == DAILY_PLAYLIST_GUID {
        let rec = build_daily_playlist_record_fast(runtime).await;
        return json_ok(json!({ "code": 0, "msg": "ok", "data": rec }));
    }
    if guid == DOWNLOAD_PLAYLIST_GUID {
        let rec = build_download_playlist_record(runtime);
        return json_ok(json!({ "code": 0, "msg": "ok", "data": rec }));
    }

    let extra = runtime.playlists.extra_track_count(&guid);
    if extra == 0 || !runtime.upstream.has_upstream() {
        return runtime.upstream.forward_streaming(req).await;
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/music/api/v1/playlist/detail");
    match runtime
        .upstream
        .request_json(Method::GET, path_and_query, Some(req.headers()), None)
        .await
    {
        Ok((status, hdrs, mut body)) => {
            if status == StatusCode::OK && body["code"].as_i64() == Some(0) {
                if let Some(data_obj) = body["data"].as_object_mut() {
                    let cur = data_obj
                        .get("trackCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    data_obj.insert("trackCount".into(), json!(cur + extra));
                }
            }
            let mut resp = json_status(status, body);
            copy_response_headers(&hdrs, resp.headers_mut(), true);
            resp
        }
        Err(e) => json_error(StatusCode::BAD_GATEWAY, &e),
    }
}

async fn handle_playlist_batch_detail(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let raw = params
        .get("guids")
        .or_else(|| params.get("guid"))
        .map(|s| s.as_str())
        .unwrap_or("");
    let guids: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let has_virtual = guids.iter().any(|g| is_virtual_playlist_guid(g));
    let has_extra = guids
        .iter()
        .any(|g| !is_virtual_playlist_guid(g) && runtime.playlists.extra_track_count(g) > 0);
    if !has_virtual && !has_extra {
        return runtime.upstream.forward_streaming(req).await;
    }

    let mut out_list: Vec<Value> = Vec::new();
    for g in &guids {
        if g == DAILY_PLAYLIST_GUID {
            out_list.push(build_daily_playlist_record_fast(runtime).await);
        } else if g == DOWNLOAD_PLAYLIST_GUID {
            out_list.push(build_download_playlist_record(runtime));
        }
    }

    let official_guids: Vec<String> = guids
        .into_iter()
        .filter(|g| !is_virtual_playlist_guid(g))
        .collect();
    if !official_guids.is_empty() && runtime.upstream.has_upstream() {
        let joined = official_guids.join(",");
        let encoded: String = url::form_urlencoded::byte_serialize(joined.as_bytes()).collect();
        let pq = format!("/music/api/v1/playlist/batch-detail?guids={encoded}");
        if let Ok((StatusCode::OK, _, payload)) = runtime
            .upstream
            .request_json(Method::GET, &pq, Some(req.headers()), None)
            .await
        {
            if payload["code"].as_i64() == Some(0) {
                let mut arr = payload["data"]["list"]
                    .as_array()
                    .or_else(|| payload["data"].as_array())
                    .cloned()
                    .unwrap_or_default();
                bump_official_playlist_counts(&mut arr, runtime);
                out_list.extend(arr);
            }
        }
    }

    json_ok(json!({
        "code": 0,
        "msg": "ok",
        "data": { "list": out_list }
    }))
}

fn slice_playlist_page(all: &[Value], page: usize, raw_size: i64) -> Vec<Value> {
    // 飞牛音乐 Web / 手机 App 打开歌单详情时常传 `page=1&size=-1` 表示不分页一次拉取全量
    if raw_size <= 0 {
        return all.to_vec();
    }
    let size = (raw_size as usize).min(1000);
    let start = page.saturating_sub(1).saturating_mul(size);
    if start >= all.len() {
        return Vec::new();
    }
    let end = (start + size).min(all.len());
    all[start..end].to_vec()
}

async fn handle_playlist_track_list(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let guid = ["playlistGUID", "playlistGuid", "guid", "id"]
        .iter()
        .find_map(|k| params.get(*k))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let page: usize = params
        .get("page")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
        .max(1);
    let raw_size: i64 = params
        .get("size")
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1);
    let sort = params.get("sort").cloned().unwrap_or_default();
    let show_prefix = runtime.env.get().show_source_prefix;

    if guid == DAILY_PLAYLIST_GUID {
        return match runtime.get_or_fetch_daily_recommend(false).await {
            Ok(bundle) => {
                let settings = runtime.env.get();
                let visible: Vec<_> = runtime
                    .playlists
                    .filter_daily_tracks(&bundle.day, &bundle.tracks)
                    .into_iter()
                    .filter_map(|e| settings.filter_track_entry(e))
                    .collect();
                let vos: Vec<Value> = visible
                    .iter()
                    .map(|e| build_fnmusic_playlist_track_vo(e, show_prefix))
                    .collect();
                let page_tracks = slice_playlist_page(&vos, page, raw_size);
                json_ok(json!({
                    "code": 0,
                    "msg": "ok",
                    "data": {
                        "list": page_tracks,
                        "total": vos.len(),
                        "sort": sort,
                    }
                }))
            }
            Err(e) => {
                log::warn!("飞牛音乐打开每日推荐歌单拉取失败: {e}");
                json_ok(json!({
                    "code": 0,
                    "msg": "ok",
                    "data": { "list": [], "total": 0, "sort": sort }
                }))
            }
        };
    }

    if guid == DOWNLOAD_PLAYLIST_GUID {
        let track_guids = runtime
            .playlists
            .get_playlist_track_guids(DOWNLOAD_PLAYLIST_GUID);
        let vos: Vec<Value> = track_guids
            .iter()
            .filter_map(|g| runtime.registry.get(g))
            .map(|e| build_fnmusic_playlist_track_vo(&e, show_prefix))
            .collect();
        let page_tracks = slice_playlist_page(&vos, page, raw_size);
        return json_ok(json!({
            "code": 0,
            "msg": "ok",
            "data": {
                "list": page_tracks,
                "total": vos.len(),
                "sort": sort,
            }
        }));
    }

    // 用户自建飞牛歌单（如 car）：合并上游本地曲目 + 本地托管的在线曲目
    let extra_guids = runtime.playlists.get_playlist_track_guids(&guid);
    if extra_guids.is_empty() {
        return runtime.upstream.forward_streaming(req).await;
    }

    let (status, hdrs, mut upstream_json) = if runtime.upstream.has_upstream() {
        let pq = req
            .uri()
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/music/api/v1/track/playlist-detail/list");
        match runtime
            .upstream
            .request_json(Method::GET, pq, Some(req.headers()), None)
            .await
        {
            Ok(r) => r,
            Err(_) => (
                StatusCode::OK,
                hyper::HeaderMap::new(),
                json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
            ),
        }
    } else {
        (
            StatusCode::OK,
            hyper::HeaderMap::new(),
            json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } }),
        )
    };

    if status == StatusCode::OK && upstream_json["code"].as_i64() == Some(0) {
        if !upstream_json["data"].is_object() {
            upstream_json["data"] = json!({ "list": [], "total": 0 });
        }
        let mut list = upstream_json["data"]["list"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let extra_vos: Vec<Value> = extra_guids
            .iter()
            .filter_map(|g| runtime.registry.get(g))
            .map(|e| build_fnmusic_playlist_track_vo(&e, show_prefix))
            .collect();
        let orig_total = upstream_json["data"]["total"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(list.len());
        let added = extra_vos.len();
        list.extend(extra_vos);
        upstream_json["data"]["list"] = Value::Array(list);
        upstream_json["data"]["total"] = json!(orig_total + added);
    }

    let mut resp = json_status(status, upstream_json);
    copy_response_headers(&hdrs, resp.headers_mut(), true);
    resp
}

fn parse_playlist_write_payload(
    params: &HashMap<String, String>,
    body: &Value,
) -> (String, Vec<String>, Option<&'static str>) {
    let pl_guid = [
        "playlistGUID",
        "playlistGuid",
        "playlist_guid",
        "guid",
        "playlistId",
        "id",
    ]
    .iter()
    .find_map(|k| {
        body.get(*k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| params.get(*k).cloned())
    })
    .unwrap_or_default()
    .trim()
    .to_string();

    let mut matched_key = None;
    let mut track_guids = Vec::new();
    for key in [
        "trackGUIDs",
        "trackGuids",
        "track_guids",
        "trackGUID",
        "trackGuid",
        "track_guid",
        "guids",
        "tracks",
        "trackIds",
        "ids",
    ] {
        if let Some(v) = body.get(key) {
            matched_key = Some(key);
            match v {
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let t = s.trim();
                            if !t.is_empty() {
                                track_guids.push(t.to_string());
                            }
                        } else if let Some(obj_g) = item
                            .get("guid")
                            .or_else(|| item.get("trackGUID"))
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                        {
                            let t = obj_g.trim();
                            if !t.is_empty() {
                                track_guids.push(t.to_string());
                            }
                        }
                    }
                }
                Value::String(s) => {
                    for part in s.split([',', ' ', '\t', '\n']) {
                        let t = part.trim();
                        if !t.is_empty() {
                            track_guids.push(t.to_string());
                        }
                    }
                }
                _ => {}
            }
            if !track_guids.is_empty() {
                break;
            }
        }
    }

    if track_guids.is_empty() {
        for key in ["trackGUID", "trackGuid", "guids"] {
            if let Some(s) = params.get(key) {
                for part in s.split(',') {
                    let t = part.trim();
                    if !t.is_empty() {
                        track_guids.push(t.to_string());
                    }
                }
            }
        }
    }

    (pl_guid, track_guids, matched_key)
}

async fn handle_playlist_add_track(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let (parts, body_bytes) = match buffer_small_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let (pl_guid, track_guids, matched_key) = parse_playlist_write_payload(&params, &body_json);

    let mut online_guids = Vec::new();
    let mut local_guids = Vec::new();
    for raw_g in &track_guids {
        if let Some(norm) = normalize_online_guid(raw_g) {
            online_guids.push(norm);
        } else {
            local_guids.push(raw_g.clone());
        }
    }

    // 1. 投递至「⬇ 下载无损到曲库」专属动作歌单：立即加入无损解密落盘任务队列！
    if pl_guid == DOWNLOAD_PLAYLIST_GUID {
        let added = runtime
            .playlists
            .add_tracks_to_playlist(DOWNLOAD_PLAYLIST_GUID, &online_guids);
        let mut enqueued = 0usize;
        for g in &online_guids {
            if let Some(entry) = runtime.registry.get(g) {
                enqueued += 1;
                let rt = runtime.clone();
                let g_owned = g.clone();
                tokio::spawn(async move {
                    match rt.enqueue_save_track(&entry, None).await {
                        Ok(task) => {
                            if task.status == TaskStatus::Completed
                                && rt.env.get().clear_after_download
                            {
                                rt.playlists.remove_tracks_from_playlist(
                                    DOWNLOAD_PLAYLIST_GUID,
                                    std::slice::from_ref(&g_owned),
                                );
                                let _ = rt.tasks.remove(&task.id);
                            }
                        }
                        Err(e) => {
                            log::warn!("歌单投递触发无损下载提示 ({}): {e}", entry.title);
                            if rt.env.get().clear_after_download && e.contains("已存在") {
                                rt.playlists.remove_tracks_from_playlist(
                                    DOWNLOAD_PLAYLIST_GUID,
                                    std::slice::from_ref(&g_owned),
                                );
                            }
                        }
                    }
                });
            }
        }
        log::info!(
            "[歌单投递下载] 用户通过「⬇ 下载无损到曲库」投递了 {} 首曲目",
            enqueued
        );
        return json_ok(json!({
            "code": 0,
            "msg": "ok",
            "data": { "added": added, "enqueued": enqueued }
        }));
    }

    // 2. 每日推荐虚拟歌单不允许外部写入，平滑返回成功
    if pl_guid == DAILY_PLAYLIST_GUID {
        return json_ok(json!({ "code": 0, "msg": "ok", "data": { "added": 0 } }));
    }

    // 3. 未指定歌单 GUID（如仅加入临时播放队列）：若包含在线曲目则平滑返回成功且不误触发下载
    if pl_guid.is_empty() {
        if !online_guids.is_empty()
            || String::from_utf8_lossy(&body_bytes).contains(crate::registry::GUID_MAGIC_PREFIX)
        {
            return json_ok(json!({ "code": 0, "msg": "ok", "data": Value::Null }));
        }
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    // 4. 用户自建飞牛歌单（如 car）：在线曲目存入 playlist-extras 附加表；若开启了加歌单即下载则顺手落盘
    let mut online_added = 0;
    if !online_guids.is_empty() {
        online_added = runtime
            .playlists
            .add_tracks_to_playlist(&pl_guid, &online_guids);
        if runtime.env.get().save_on_add_to_playlist {
            for g in &online_guids {
                if let Some(entry) = runtime.registry.get(g) {
                    let rt = runtime.clone();
                    tokio::spawn(async move {
                        let _ = rt.enqueue_save_track(&entry, None).await;
                    });
                }
            }
        }
    }

    if local_guids.is_empty() {
        return json_ok(json!({
            "code": 0,
            "msg": "ok",
            "data": { "added": online_added }
        }));
    }

    if online_guids.is_empty() {
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    // 混合勾选了本地曲目 + 在线曲目时：剔除在线 GUID 后把本地 GUID 转发给官方曲库
    let mut cleaned_body = body_json.clone();
    if let (Some(k), Some(obj)) = (matched_key, cleaned_body.as_object_mut()) {
        obj.insert(k.to_string(), json!(local_guids));
    }
    let cleaned_bytes = Bytes::from(serde_json::to_vec(&cleaned_body).unwrap_or_default());
    let _ = runtime.upstream.forward_buffered(parts, cleaned_bytes).await;
    json_ok(json!({
        "code": 0,
        "msg": "ok",
        "data": { "added": online_added + local_guids.len() }
    }))
}

async fn handle_playlist_remove_track(
    req: Request<Incoming>,
    runtime: &Arc<AppRuntime>,
) -> Response<HttpBody> {
    let params = parse_query_map(req.uri().query());
    let (parts, body_bytes) = match buffer_small_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let (pl_guid, track_guids, matched_key) = parse_playlist_write_payload(&params, &body_json);

    let mut online_guids = Vec::new();
    let mut local_guids = Vec::new();
    for raw_g in &track_guids {
        if let Some(norm) = normalize_online_guid(raw_g) {
            online_guids.push(norm);
        } else {
            local_guids.push(raw_g.clone());
        }
    }

    if pl_guid == DAILY_PLAYLIST_GUID {
        let (today_ymd, _) = today_date_cn();
        let removed = runtime
            .playlists
            .remove_from_daily(&today_ymd, &online_guids);
        return json_ok(json!({ "code": 0, "msg": "ok", "data": { "removed": removed } }));
    }

    if pl_guid == DOWNLOAD_PLAYLIST_GUID {
        let removed = runtime
            .playlists
            .remove_tracks_from_playlist(DOWNLOAD_PLAYLIST_GUID, &online_guids);
        return json_ok(json!({ "code": 0, "msg": "ok", "data": { "removed": removed } }));
    }

    if pl_guid.is_empty() {
        if !online_guids.is_empty()
            || String::from_utf8_lossy(&body_bytes).contains(crate::registry::GUID_MAGIC_PREFIX)
        {
            return json_ok(json!({ "code": 0, "msg": "ok", "data": Value::Null }));
        }
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    let removed_online = if !online_guids.is_empty() {
        runtime
            .playlists
            .remove_tracks_from_playlist(&pl_guid, &online_guids)
    } else {
        0
    };

    if local_guids.is_empty() {
        return json_ok(json!({
            "code": 0,
            "msg": "ok",
            "data": { "removed": removed_online }
        }));
    }
    if online_guids.is_empty() {
        return runtime.upstream.forward_buffered(parts, body_bytes).await;
    }

    let mut cleaned_body = body_json.clone();
    if let (Some(k), Some(obj)) = (matched_key, cleaned_body.as_object_mut()) {
        obj.insert(k.to_string(), json!(local_guids));
    }
    let cleaned_bytes = Bytes::from(serde_json::to_vec(&cleaned_body).unwrap_or_default());
    let _ = runtime.upstream.forward_buffered(parts, cleaned_bytes).await;
    json_ok(json!({
        "code": 0,
        "msg": "ok",
        "data": { "removed": removed_online + local_guids.len() }
    }))
}
