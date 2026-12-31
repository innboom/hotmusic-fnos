//! 飞牛桌面网关管理接口 (`<应用目录>/hotmusic-fnos.sock` -> `/app/hotmusic-fnos/`)。
//!
//! 提供：
//! - 内嵌单页管理面板 (`webui.html`)
//! - 默认保存音质、保存目录、启用音源、落盘策略配置读写 (`/api/settings`)
//! - 飞牛 NAS 存储卷目录浏览、新建文件夹与权限检测 (`/api/fs/*`)
//! - QQ 音乐 / 网易云音乐 / 酷狗音乐 扫码与手动凭据登录 (`/api/login/*`)
//! - 下载任务队列监控、重试、删除与在线搜索/手动保存测试 (`/api/tasks*`, `/api/test/*`)

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use hotdownloader_core::platforms;
use hotdownloader_core::platforms::qqmusic::login::{self as qq_login, LoginCredentialStore};
use hotdownloader_core::task::contract::TaskStatus;
use hotdownloader_core::task::service::TaskService;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{detect_fnos_music_dirs, FnOsSettings, ALL_AUDIO_EXTENSIONS, ALL_QUALITIES};
use crate::custom_sources::UpsertHttpSourceInput;
use crate::fnmusic_proxy::serve_local_file_with_range;
use crate::recommend::DOWNLOAD_PLAYLIST_GUID;
use crate::registry::make_disguised_guid;
use crate::runtime::{AppRuntime, OnlineSearchError};
use crate::upstream::{json_error, json_ok, HttpBody};

const WEBUI_HTML: &str = include_str!("webui.html");
pub const GATEWAY_PREFIX: &str = "/app/hotmusic-fnos";

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    map
}

async fn read_json_body(req: Request<Incoming>) -> Result<Value, String> {
    let limited = Limited::new(req.into_body(), 4 * 1024 * 1024);
    let bytes = limited
        .collect()
        .await
        .map_err(|e| format!("读取请求体失败: {e}"))?
        .to_bytes();
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("解析 JSON 失败: {e}"))
}

pub async fn handle_admin_request(
    req: Request<Incoming>,
    runtime: Arc<AppRuntime>,
) -> Result<Response<HttpBody>, Infallible> {
    // 若经过飞牛桌面网关且明确标记非管理员，拒绝访问
    if let Some(is_admin) = req
        .headers()
        .get("x-trim-isadmin")
        .and_then(|v| v.to_str().ok())
    {
        if !is_admin.eq_ignore_ascii_case("true") {
            return Ok(json_error(StatusCode::FORBIDDEN, "仅飞牛管理员可访问扩展设置"));
        }
    }

    let raw_path = req.uri().path().to_string();
    let path = match raw_path.strip_prefix(GATEWAY_PREFIX) {
        Some("") => "/",
        Some(stripped) => stripped,
        None => raw_path.as_str(),
    }
    .to_string();

    let method = req.method().clone();
    let query = parse_query(req.uri().query());

    // 1. 管理界面首页
    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .header("cache-control", "no-store")
            .body(Full::new(Bytes::from_static(WEBUI_HTML.as_bytes())).boxed_unsync())
            .unwrap());
    }

    // 2. 运行状态与环境探测
    if method == Method::GET && path == "/api/status" {
        let settings = runtime.sync_settings_with_auth();
        let (reg_total, reg_favs, reg_saved) = runtime.registry.stats();
        let tasks = runtime.tasks.list();
        let active_tasks = tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Waiting | TaskStatus::Downloading | TaskStatus::Processing))
            .count();
        let completed_tasks = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Completed)
            .count();
        let feiniu_dl_records = runtime.playlists.extra_track_count(DOWNLOAD_PLAYLIST_GUID);
        let save_dir_path = Path::new(&settings.save_dir);
        let save_dir_exists = save_dir_path.is_dir();

        return Ok(json_ok(json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "platform": crate::updater::current_fnos_platform(),
            "update": runtime.updater.peek_cached(),
            "takeoverActive": runtime.takeover_active.load(Ordering::Relaxed),
            "upstreamConnected": runtime.upstream.has_upstream(),
            "upstreamEndpoint": runtime.upstream.endpoint_display(),
            "saveDir": settings.save_dir,
            "saveDirExists": save_dir_exists,
            "detectedMusicDirs": detect_fnos_music_dirs(),
            "qualities": ALL_QUALITIES,
            "audioExtensions": ALL_AUDIO_EXTENSIONS,
            "customSourcesCount": runtime.custom_sources.list().len(),
            "enabledCustomSourcesCount": runtime.custom_sources.enabled_count(),
            "customSupportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
            "stats": {
                "indexedTracks": reg_total,
                "favoritedTracks": reg_favs,
                "savedTracks": reg_saved,
                "activeTasks": active_tasks,
                "completedTasks": completed_tasks,
                "feiniuDownloadRecords": feiniu_dl_records,
            }
        })));
    }

    // 3. 配置读取与保存
    if method == Method::GET && path == "/api/settings" {
        return Ok(json_ok(json!({
            "ok": true,
            "settings": runtime.sync_settings_with_auth(),
        })));
    }
    if method == Method::POST && path == "/api/settings" {
        return Ok(match read_json_body(req).await {
            Ok(val) => match serde_json::from_value::<FnOsSettings>(val) {
                Ok(next) => match runtime.update_settings(next) {
                    Ok(saved) => json_ok(json!({ "ok": true, "settings": saved })),
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                },
                Err(e) => json_error(StatusCode::BAD_REQUEST, &format!("设置字段格式错误: {e}")),
            },
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 4. 飞牛 NAS 目录浏览与创建（方便直接在网页里点选 /vol1/... 保存目录）
    if method == Method::GET && path == "/api/fs/dirs" {
        let requested = query.get("path").map(|s| s.trim()).unwrap_or("");
        return Ok(handle_list_dirs(requested));
    }
    if method == Method::POST && path == "/api/fs/mkdir" {
        return Ok(match read_json_body(req).await {
            Ok(val) => {
                let target = val["path"].as_str().unwrap_or("").trim();
                if target.is_empty() || !Path::new(target).is_absolute() || target.contains("..") {
                    json_error(StatusCode::BAD_REQUEST, "请输入合法的绝对目录路径")
                } else {
                    match std::fs::create_dir_all(target) {
                        Ok(()) => json_ok(json!({ "ok": true, "path": target })),
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &format!("创建目录失败: {e}")),
                    }
                }
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 5. 四大平台登录状态汇总与扫码/手动凭据登录
    if method == Method::GET && path == "/api/login/all" {
        let qq = qq_login::get_login_status(runtime.qq_store.as_ref())
            .await
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({ "logged_in": false, "uin": "" }));
        let netease = match platforms::netease::login::execute(
            &runtime.netease_store,
            "status",
            "",
            None,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                let has_saved_cookie = runtime
                    .netease_store
                    .cookie()
                    .map(|c| c.contains("MUSIC_U="))
                    .unwrap_or(false);
                if has_saved_cookie
                    && !platforms::login_status::is_auth_error(
                        platforms::Platform::Netease,
                        &e,
                    )
                {
                    json!({ "logged_in": true, "userid": "已保存凭据" })
                } else {
                    json!({ "logged_in": false, "userid": "" })
                }
            }
        };
        let kugou = platforms::kugou::login::execute(&runtime.kugou_store, "status", "", None)
            .await
            .unwrap_or_else(|_| json!({ "logged_in": false, "userid": "" }));

        return Ok(json_ok(json!({
            "ok": true,
            "kuwo": { "logged_in": true, "mode": "免登录直连（支持臻品母带 / Hi-Res / FLAC 解密）" },
            "qqmusic": qq,
            "netease": netease,
            "kugou": kugou,
        })));
    }

    // QQ 音乐登录
    if method == Method::POST && path == "/api/login/qqmusic/qr" {
        let store: Arc<dyn LoginCredentialStore> = runtime.qq_store.clone();
        return Ok(match qq_login::create_qr_login(store).await {
            Ok(raw) => {
                let mut v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                if let Some(b64) = v["qr_base64"].as_str() {
                    if !b64.starts_with("data:") {
                        v["qr_image"] = json!(format!("data:image/png;base64,{b64}"));
                    } else {
                        v["qr_image"] = json!(b64);
                    }
                }
                json_ok(v)
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::GET && path.starts_with("/api/login/qqmusic/qr/") {
        let id = path.trim_start_matches("/api/login/qqmusic/qr/");
        return Ok(match qq_login::check_qr_login(id.to_string()).await {
            Ok(raw) => {
                let v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                if v["status"].as_str() == Some("confirmed") || v["logged_in"].as_bool() == Some(true) {
                    runtime.on_auth_changed();
                }
                json_ok(v)
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path == "/api/login/qqmusic/manual" {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct QqManual {
            #[serde(default)]
            uin: String,
            authst: String,
            refresh_token: Option<String>,
            refresh_key: Option<String>,
        }
        return Ok(match read_json_body(req).await {
            Ok(v) => match serde_json::from_value::<QqManual>(v) {
                Ok(m) => {
                    let has_refresh = m
                        .refresh_token
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        || m.refresh_key
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty());
                    let verified = match qq_login::parse_manual_credentials(&m.uin, &m.authst) {
                        Ok((parsed_uin, parsed_authst)) => {
                            if !has_refresh {
                                qq_login::verify_manual_credentials(&parsed_uin, &parsed_authst)
                                    .await
                                    .map(|()| (parsed_uin, parsed_authst))
                            } else {
                                Ok((parsed_uin, parsed_authst))
                            }
                        }
                        Err(e) => Err(e),
                    };
                    match verified {
                        Ok((parsed_uin, parsed_authst)) => match qq_login::login_with_uin_authst(
                            runtime.qq_store.as_ref(),
                            parsed_uin,
                            parsed_authst,
                            m.refresh_token,
                            m.refresh_key,
                            None,
                            None,
                        )
                        .await
                        {
                            Ok(raw) => {
                                runtime.on_auth_changed();
                                json_ok(
                                    serde_json::from_str(&raw)
                                        .unwrap_or_else(|_| json!({"ok":true})),
                                )
                            }
                            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                        },
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                }
                Err(e) => json_error(StatusCode::BAD_REQUEST, &e.to_string()),
            },
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path == "/api/login/qqmusic/logout" {
        return Ok(match qq_login::logout(runtime.qq_store.as_ref()).await {
            Ok(()) => {
                let settings = runtime.on_auth_changed();
                json_ok(json!({ "ok": true, "settings": settings }))
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 网易云登录（action: qr | check | manual | logout | status）
    if method == Method::POST && path == "/api/login/netease" {
        #[derive(Deserialize)]
        struct NeteaseIn {
            action: String,
            #[serde(default)]
            id: String,
            credentials: Option<platforms::netease::login::ManualCredentials>,
        }
        return Ok(match read_json_body(req).await {
            Ok(v) => match serde_json::from_value::<NeteaseIn>(v) {
                Ok(input) => {
                    let act = input.action.clone();
                    match platforms::netease::login::execute(
                        &runtime.netease_store,
                        &input.action,
                        &input.id,
                        input.credentials,
                    )
                    .await
                    {
                        Ok(out) => {
                            if act == "manual"
                                || act == "logout"
                                || out["status"].as_str() == Some("confirmed")
                                || out["logged_in"].as_bool() == Some(true)
                            {
                                runtime.on_auth_changed();
                            }
                            json_ok(out)
                        }
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                }
                Err(e) => json_error(StatusCode::BAD_REQUEST, &e.to_string()),
            },
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 酷狗登录（action: qr | check | manual | logout | status）
    if method == Method::POST && path == "/api/login/kugou" {
        #[derive(Deserialize)]
        struct KugouIn {
            action: String,
            #[serde(default)]
            id: String,
            credentials: Option<platforms::kugou::login::ManualCredentials>,
        }
        return Ok(match read_json_body(req).await {
            Ok(v) => match serde_json::from_value::<KugouIn>(v) {
                Ok(input) => {
                    let act = input.action.clone();
                    let creds_res = if act == "manual" {
                        match input.credentials.as_ref() {
                            Some(raw_creds) => platforms::kugou::login::verify_manual_credentials(
                                &runtime.kugou_store,
                                raw_creds,
                            )
                            .await
                            .map(Some),
                            None => Err("缺少酷狗凭据".to_string()),
                        }
                    } else {
                        Ok(input.credentials)
                    };
                    match creds_res {
                        Ok(verified_creds) => match platforms::kugou::login::execute(
                            &runtime.kugou_store,
                            &input.action,
                            &input.id,
                            verified_creds,
                        )
                        .await
                        {
                            Ok(out) => {
                                if act == "manual"
                                    || act == "logout"
                                    || out["status"].as_str() == Some("confirmed")
                                    || out["logged_in"].as_bool() == Some(true)
                                {
                                    runtime.on_auth_changed();
                                }
                                json_ok(out)
                            }
                            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                        },
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                }
                Err(e) => json_error(StatusCode::BAD_REQUEST, &e.to_string()),
            },
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 6. 下载任务队列查询、控制与已完成无损音频浏览器直下
    if method == Method::GET && path.starts_with("/api/tracks/") && path.ends_with("/status") {
        let rest = path.trim_start_matches("/api/tracks/");
        let guid = rest.trim_end_matches("/status").trim_end_matches('/');
        if let Some(entry) = runtime.registry.get(guid) {
            let ready = entry
                .saved_path
                .as_deref()
                .is_some_and(|p| Path::new(p).is_file());
            return Ok(json_ok(json!({
                "ok": true,
                "ready": ready,
                "savedPath": entry.saved_path,
            })));
        }
        return Ok(json_error(StatusCode::NOT_FOUND, "未找到该曲目"));
    }

    if matches!(method, Method::GET | Method::HEAD) && path.starts_with("/api/tracks/") && path.ends_with("/file") {
        let rest = path.trim_start_matches("/api/tracks/");
        let guid = rest.trim_end_matches("/file").trim_end_matches('/');
        if let Some(entry) = runtime.registry.get(guid) {
            if let Some(p_str) = entry.saved_path.as_deref() {
                let p = Path::new(p_str);
                if p.is_file() {
                    let fname = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| format!("{} - {}.flac", entry.title, entry.artist));
                    let range_hdr = req.headers().get("range").and_then(|v| v.to_str().ok());
                    return Ok(serve_local_file_with_range(
                        p,
                        range_hdr,
                        method == Method::HEAD,
                        Some(&fname),
                    )
                    .await);
                }
            }
        }
        return Ok(json_error(StatusCode::NOT_FOUND, "该曲目尚未落盘或本地音频文件不存在"));
    }

    if matches!(method, Method::GET | Method::HEAD) && path.starts_with("/api/tasks/") && path.ends_with("/file") {
        let rest = path.trim_start_matches("/api/tasks/");
        let task_id = rest.trim_end_matches("/file").trim_end_matches('/');
        if let Some(task) = runtime.tasks.get(task_id) {
            if task.status == TaskStatus::Completed {
                if let Some(p_str) = task.file_path.as_deref().or(task.save_path.as_deref()) {
                    let p = Path::new(p_str);
                    if p.is_file() {
                        let fname = p
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| format!("{} - {}.flac", task.song_title, task.artist));
                        let range_hdr = req
                            .headers()
                            .get("range")
                            .and_then(|v| v.to_str().ok());
                        return Ok(serve_local_file_with_range(
                            p,
                            range_hdr,
                            method == Method::HEAD,
                            Some(&fname),
                        )
                        .await);
                    }
                }
            }
        }
        return Ok(json_error(StatusCode::NOT_FOUND, "该下载任务尚未完成或本地音频文件不存在"));
    }

    if method == Method::GET && path == "/api/tasks" {
        let mut list = runtime.tasks.list();
        list.sort_by(|a, b| b.added_at.cmp(&a.added_at));
        let feiniu_records = runtime.playlists.extra_track_count(DOWNLOAD_PLAYLIST_GUID);
        return Ok(json_ok(json!({
            "ok": true,
            "tasks": list,
            "feiniuDownloadRecords": feiniu_records,
        })));
    }
    if method == Method::POST && path == "/api/tasks/clear-completed" {
        return Ok(match runtime.clear_all_finished_records().await {
            Ok((removed_tasks, removed_feiniu)) => json_ok(json!({
                "ok": true,
                "removed": removed_tasks,
                "removedTasks": removed_tasks,
                "removedFeiniuRecords": removed_feiniu,
            })),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path.starts_with("/api/tasks/") {
        let rest = path.trim_start_matches("/api/tasks/");
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 2 {
            let id = parts[0].to_string();
            let action = parts[1];
            let service = TaskService::new(&runtime.tasks, &runtime.engine, runtime.env.as_ref());
            let body = read_json_body(req).await.unwrap_or_else(|_| json!({}));
            let delete_file = body["deleteFile"].as_bool().unwrap_or(false);
            let maybe_guid = if action == "remove" {
                runtime
                    .tasks
                    .get(&id)
                    .map(|t| make_disguised_guid(&t.platform, &t.song_mid))
            } else {
                None
            };
            let res = match action {
                "pause" => service.pause_task(id).await.map(|_| json!({"ok":true})),
                "resume" => service.resume_task(id).await.map(|_| json!({"ok":true})),
                "retry" => service.retry_task(id).await.map(|r| json!({"ok":true,"retried":r})),
                "remove" => {
                    let r = service.remove_task(id, delete_file).await.map(|_| json!({"ok":true}));
                    if r.is_ok() {
                        if let Some(g) = maybe_guid {
                            runtime.playlists.remove_tracks_from_playlist(
                                DOWNLOAD_PLAYLIST_GUID,
                                std::slice::from_ref(&g),
                            );
                        }
                    }
                    r
                }
                _ => Err("不支持的任务操作".into()),
            };
            return Ok(match res {
                Ok(v) => json_ok(v),
                Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
            });
        }
    }

    // 7. 每日推荐查询、强制刷新与整单一键落盘
    if method == Method::GET && path == "/api/daily-recommend" {
        let force = matches!(
            query.get("refresh").map(|s| s.as_str()),
            Some("1" | "true" | "yes")
        );
        let settings = runtime.env.get();
        return Ok(match runtime.get_or_fetch_daily_recommend(force).await {
            Ok(bundle) => {
                let visible: Vec<_> = runtime
                    .playlists
                    .filter_daily_tracks(&bundle.day, &bundle.tracks)
                    .into_iter()
                    .filter_map(|e| settings.filter_track_entry(e))
                    .collect();
                json_ok(json!({
                    "ok": true,
                    "enabled": settings.daily_recommend_enabled,
                    "requestedPlatform": settings.daily_recommend_platform,
                    "resolvedPlatform": bundle.resolved_platform,
                    "personalized": bundle.personalized,
                    "sourceLabel": bundle.source_label,
                    "day": bundle.day,
                    "updatedAt": bundle.updated_at,
                    "tracks": visible,
                }))
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path == "/api/daily-recommend/save-all" {
        return Ok(match runtime.get_or_fetch_daily_recommend(false).await {
            Ok(bundle) => {
                let settings = runtime.env.get();
                let visible: Vec<_> = runtime
                    .playlists
                    .filter_daily_tracks(&bundle.day, &bundle.tracks)
                    .into_iter()
                    .filter_map(|e| settings.filter_track_entry(e))
                    .collect();
                let mut enqueued = 0usize;
                for entry in &visible {
                    if runtime.enqueue_save_track(entry, None).await.is_ok() {
                        enqueued += 1;
                    }
                }
                json_ok(json!({ "ok": true, "enqueued": enqueued, "total": visible.len() }))
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 8. 管理页内搜歌（支持分页、每页条数、临时指定单一已认证音源或按全局启用音源）& 保存单曲到设定目录 & 手动触发飞牛曲库扫描
    if method == Method::POST && path == "/api/test/search" {
        return Ok(match read_json_body(req).await {
            Ok(v) => {
                let keyword = v["keyword"].as_str().unwrap_or("").trim().to_string();
                let specific_plat = v["platform"].as_str().unwrap_or("").trim().to_string();
                let page = v["page"]
                    .as_u64()
                    .or_else(|| v["page"].as_str().and_then(|s| s.parse().ok()))
                    .unwrap_or(1)
                    .clamp(1, 100) as usize;
                let page_size = v["pageSize"]
                    .as_u64()
                    .or_else(|| v["pageSize"].as_str().and_then(|s| s.parse().ok()))
                    .or_else(|| v["limit"].as_u64())
                    .unwrap_or(20)
                    .clamp(5, 100) as usize;
                let refresh = v["refresh"].as_bool().unwrap_or(false);

                if keyword.is_empty() {
                    return Ok(json_ok(json!({
                        "ok": true,
                        "tracks": [],
                        "page": 1,
                        "pageSize": page_size,
                        "loadedTotal": 0,
                        "loadedPages": 0,
                        "hasMore": false,
                        "totalHint": Value::Null,
                    })));
                }

                let offset = (page - 1).saturating_mul(page_size);
                let plat_opt = if specific_plat.is_empty() {
                    None
                } else {
                    Some(specific_plat.as_str())
                };
                match runtime
                    .search_online_window(&keyword, plat_opt, offset, page_size, true, refresh)
                    .await
                {
                    Ok(win) => {
                        let loaded_pages = if win.loaded_total == 0 {
                            0
                        } else {
                            win.loaded_total.div_ceil(page_size)
                        };
                        json_ok(json!({
                            "ok": true,
                            "tracks": win.tracks,
                            "page": page,
                            "pageSize": page_size,
                            "loadedTotal": win.loaded_total,
                            "loadedPages": loaded_pages,
                            "hasMore": win.has_more,
                            "totalHint": win.upstream_total_hint,
                        }))
                    }
                    Err(OnlineSearchError::BadRequest(msg)) => {
                        json_error(StatusCode::BAD_REQUEST, &msg)
                    }
                    Err(OnlineSearchError::Upstream(msg)) => {
                        json_error(StatusCode::BAD_REQUEST, &msg)
                    }
                }
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path == "/api/test/save" {
        return Ok(match read_json_body(req).await {
            Ok(v) => {
                let guid = v["guid"].as_str().unwrap_or("");
                let quality = v["quality"].as_str();
                if let Some(entry) = runtime.registry.get(guid) {
                    match runtime.enqueue_save_track(&entry, quality).await {
                        Ok(task) => json_ok(json!({ "ok": true, "task": task })),
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                } else {
                    json_error(StatusCode::NOT_FOUND, "未找到该在线曲目，请重新搜索")
                }
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }
    if method == Method::POST && path == "/api/scan-library" {
        return Ok(match runtime.upstream.trigger_library_scan().await {
            Ok(()) => json_ok(json!({ "ok": true })),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    // 8.5 GitHub Releases 新版本检测接口 (`/api/update/check?force=1`)
    if method == Method::GET && path == "/api/update/check" {
        let force = matches!(
            query.get("force").or_else(|| query.get("refresh")).map(|s| s.as_str()),
            Some("1" | "true" | "yes")
        );
        let result = runtime.updater.check(force).await;
        return Ok(json_ok(json!({
            "ok": true,
            "update": result,
        })));
    }

    // 9. 自定义音源管理（洛雪 LX Music .js 脚本导入/链接更新/测试 & 通用第三方 HTTP API 音源配置）
    if method == Method::GET && path == "/api/custom-sources" {
        let settings = runtime.sync_settings_with_auth();
        return Ok(json_ok(json!({
            "ok": true,
            "sources": runtime.custom_sources.list(),
            "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
            "settings": settings,
        })));
    }

    if method == Method::POST && path == "/api/custom-sources/import-lx" {
        return Ok(match read_json_body(req).await {
            Ok(v) => {
                let script = v["script"].as_str().unwrap_or("").to_string();
                let url = v["url"].as_str().unwrap_or("").trim().to_string();
                let replace_id = v["replaceId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let override_name = v["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let res = if !script.trim().is_empty() {
                    let url_opt = (!url.is_empty()).then_some(url);
                    runtime
                        .custom_sources
                        .import_lx_script(script, url_opt, replace_id, override_name)
                        .await
                } else if !url.is_empty() {
                    runtime
                        .custom_sources
                        .import_lx_from_url(&url, replace_id)
                        .await
                } else {
                    Err("请上传/粘贴 .js 音源脚本内容，或填入在线脚本 URL".into())
                };

                match res {
                    Ok(entry) => {
                        let settings = runtime.on_custom_sources_changed();
                        json_ok(json!({
                            "ok": true,
                            "source": entry,
                            "sources": runtime.custom_sources.list(),
                            "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                            "settings": settings,
                        }))
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                }
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    if method == Method::POST && path == "/api/custom-sources/upsert-http" {
        return Ok(match read_json_body(req).await {
            Ok(v) => match serde_json::from_value::<UpsertHttpSourceInput>(v) {
                Ok(input) => match runtime.custom_sources.upsert_http_source(input) {
                    Ok(entry) => {
                        let settings = runtime.on_custom_sources_changed();
                        json_ok(json!({
                            "ok": true,
                            "source": entry,
                            "sources": runtime.custom_sources.list(),
                            "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                            "settings": settings,
                        }))
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                },
                Err(e) => json_error(StatusCode::BAD_REQUEST, &format!("参数格式错误: {e}")),
            },
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        });
    }

    if method == Method::POST && path.starts_with("/api/custom-sources/") {
        let rest = path.trim_start_matches("/api/custom-sources/");
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 2 {
            let id = parts[0];
            let action = parts[1];
            let body = read_json_body(req).await.unwrap_or_else(|_| json!({}));

            return Ok(match action {
                "toggle" => {
                    let enabled = body["enabled"].as_bool().unwrap_or(true);
                    match runtime.custom_sources.set_enabled(id, enabled) {
                        Ok(entry) => {
                            let settings = runtime.on_custom_sources_changed();
                            json_ok(json!({
                                "ok": true,
                                "source": entry,
                                "sources": runtime.custom_sources.list(),
                                "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                                "settings": settings,
                            }))
                        }
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                }
                "move" => {
                    let dir = body["direction"].as_str().unwrap_or("up");
                    match runtime.custom_sources.move_source(id, dir) {
                        Ok(list) => {
                            let settings = runtime.on_custom_sources_changed();
                            json_ok(json!({
                                "ok": true,
                                "sources": list,
                                "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                                "settings": settings,
                            }))
                        }
                        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                    }
                }
                "refresh" => match runtime.custom_sources.refresh_lx_source(id).await {
                    Ok(entry) => {
                        let settings = runtime.on_custom_sources_changed();
                        json_ok(json!({
                            "ok": true,
                            "source": entry,
                            "sources": runtime.custom_sources.list(),
                            "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                            "settings": settings,
                        }))
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                },
                "remove" => match runtime.custom_sources.remove_source(id) {
                    Ok(_) => {
                        let settings = runtime.on_custom_sources_changed();
                        json_ok(json!({
                            "ok": true,
                            "sources": runtime.custom_sources.list(),
                            "supportedPlatforms": runtime.custom_sources.supported_platforms_summary(),
                            "settings": settings,
                        }))
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                },
                "test" => handle_test_custom_source(&runtime, id, &body).await,
                _ => json_error(StatusCode::NOT_FOUND, "未知自定义音源操作"),
            });
        }
    }

    Ok(json_error(StatusCode::NOT_FOUND, "未知管理接口"))
}

async fn handle_test_custom_source(
    runtime: &Arc<AppRuntime>,
    id: &str,
    body: &Value,
) -> Response<HttpBody> {
    let Some(source) = runtime.custom_sources.get_by_id(id) else {
        return json_error(StatusCode::NOT_FOUND, "未找到该自定义音源");
    };
    let requested_plat = body["platform"].as_str().unwrap_or("").trim();
    let keyword = body["keyword"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("晴天 周杰伦");

    let candidate_caps: Vec<_> = if !requested_plat.is_empty() {
        source
            .capabilities
            .iter()
            .filter(|c| c.platform == requested_plat)
            .collect()
    } else {
        // 按代表性与稳定性依次轮询该音源声明支持的全部平台：单平台搜索波动或偶发限流时自动切下一平台验证
        let mut ordered = Vec::new();
        for p in ["qqmusic", "kuwo", "netease", "kugou", "migu"] {
            if let Some(c) = source
                .capabilities
                .iter()
                .find(|c| c.platform == p && c.actions.iter().any(|a| a == "musicUrl"))
            {
                ordered.push(c);
            }
        }
        if ordered.is_empty() {
            ordered.extend(source.capabilities.iter());
        }
        ordered
    };
    if candidate_caps.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "该音源未配置可测试的平台");
    }

    let quality_pref = ["hires", "flac", "320kmp3", "128kmp3", "臻品母带", "超清母带"];
    let mut plat_errors = Vec::new();

    for cap in candidate_caps {
        let Ok(plat_enum) = cap.platform.parse::<hotdownloader_core::platforms::Platform>() else {
            continue;
        };

        // 搜索一首真实候选歌曲进行端到端取链测试（临时不依赖该音源是否已开启全局勾选）
        let win = match runtime
            .search_single_platform_raw(&cap.platform, keyword, 5)
            .await
        {
            Ok(tracks) if !tracks.is_empty() => tracks,
            Ok(_) => {
                plat_errors.push(format!("{}: 测试搜索未返回候选曲目", cap.platform));
                continue;
            }
            Err(e) => {
                plat_errors.push(format!("{}: 搜索失败 ({e})", cap.platform));
                continue;
            }
        };

        let mut last_plat_err = String::new();
        for track in win.iter().take(2) {
            let mut candidate_items: Vec<_> = quality_pref
                .iter()
                .filter(|&&q| cap.mapped_qualities.iter().any(|mq| mq == q))
                .filter_map(|&q| track.qualities.iter().find(|item| item.quality == q))
                .collect();
            if candidate_items.is_empty() {
                if let Some(first) = track.qualities.first() {
                    candidate_items.push(first);
                }
            }
            for q_item in candidate_items {
                let started = Instant::now();
                match runtime
                    .custom_sources
                    .resolve_with_single_source(
                        &source,
                        plat_enum,
                        &track.song_mid,
                        &q_item.filename,
                        Some(track),
                    )
                    .await
                {
                    Ok((url, ekey)) => {
                        let host_preview = reqwest::Url::parse(&url)
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_string))
                            .unwrap_or_default();
                        return json_ok(json!({
                            "ok": true,
                            "platform": cap.platform,
                            "song": format!("{} - {}", track.title, track.artist),
                            "quality": q_item.quality,
                            "host": host_preview,
                            "url": url,
                            "hasEkey": !ekey.is_empty(),
                            "elapsedMs": started.elapsed().as_millis() as u64,
                        }));
                    }
                    Err(e) => {
                        last_plat_err = e;
                    }
                }
            }
        }
        if !last_plat_err.is_empty() {
            plat_errors.push(format!("{}: {last_plat_err}", cap.platform));
        }
    }

    let last_err = plat_errors.join("；");

    json_error(
        StatusCode::BAD_REQUEST,
        &format!(
            "音源取链测试未通过: {}",
            if last_err.is_empty() {
                "未匹配到可解析的音质档位".to_string()
            } else {
                last_err
            }
        ),
    )
}

fn handle_list_dirs(requested: &str) -> Response<HttpBody> {
    // 默认展示飞牛存储卷列表 (/vol1, /vol2...) 或根目录
    if requested.is_empty() {
        let mut roots = Vec::new();
        for idx in 1..=16 {
            let p = format!("/vol{idx}");
            if Path::new(&p).is_dir() {
                roots.push(json!({ "name": format!("存储空间 {idx} ({p})"), "path": p }));
            }
        }
        #[cfg(windows)]
        {
            for letter in b'C'..=b'Z' {
                let drv = format!("{}:\\", letter as char);
                if Path::new(&drv).is_dir() {
                    roots.push(json!({ "name": drv.clone(), "path": drv }));
                }
            }
        }
        if roots.is_empty() && Path::new("/").is_dir() {
            roots.push(json!({ "name": "/ (根目录)", "path": "/" }));
        }
        return json_ok(json!({
            "ok": true,
            "current": "",
            "parent": "",
            "dirs": roots,
        }));
    }

    let path = PathBuf::from(requested);
    if !path.is_absolute() || requested.contains("..") {
        return json_error(StatusCode::BAD_REQUEST, "目录路径必须为合法绝对路径");
    }

    let mut subdirs = Vec::new();
    match std::fs::read_dir(&path) {
        Ok(rd) => {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name.starts_with('@') {
                    continue;
                }
                if entry.path().is_dir() {
                    subdirs.push((
                        name.clone(),
                        entry.path().to_string_lossy().to_string(),
                    ));
                }
            }
        }
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("无法读取目录 '{}': {e}", path.display()),
            );
        }
    }
    subdirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let dirs_json: Vec<Value> = subdirs
        .into_iter()
        .map(|(name, p)| json!({ "name": name, "path": p }))
        .collect();
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    json_ok(json!({
        "ok": true,
        "current": path.to_string_lossy(),
        "parent": parent,
        "dirs": dirs_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qq_and_kugou_manual_cookie_parsers_and_auth_codes_work() {
        // 1. QQ 音乐完整 Cookie 提取（自动剥离 o0 前缀）
        let (uin, key) = qq_login::parse_manual_credentials(
            "",
            "pgv_pvid=123; uin=o012345678; qm_keyst=Q_H_L_63kAbcDef; fqm_pvqid=xyz",
        )
        .expect("should parse y.qq.com cookie");
        assert_eq!(uin, "12345678");
        assert_eq!(key, "Q_H_L_63kAbcDef");

        // 2. QQ 音乐微信登录 W_X_ 凭据与独立输入框
        let (uin2, key2) =
            qq_login::parse_manual_credentials("O00998877", "W_X_63kWechatToken").unwrap();
        assert_eq!(uin2, "998877");
        assert_eq!(key2, "W_X_63kWechatToken");
        assert!(qq_login::is_credential_rejection(
            "接口错误: code=2000（未登录）"
        ));

        // 3. 酷狗完整 Cookie 提取
        let kg = platforms::kugou::login::parse_manual_input(
            &platforms::kugou::login::ManualCredentials {
                userid: String::new(),
                token: "kg_mid=987654321; KugouID=66554433; t=tok123456789; kg_dfid=0RA8YqTest"
                    .into(),
                mid: String::new(),
                dfid: String::new(),
            },
        )
        .expect("should parse kugou cookie");
        assert_eq!(kg.userid, "66554433");
        assert_eq!(kg.token, "tok123456789");
        assert_eq!(kg.mid, "987654321");
        assert_eq!(kg.dfid, "0RA8YqTest");

        // 4. 酷狗 20017 / 20018 明确识别为认证失效
        assert!(platforms::login_status::is_auth_error(
            platforms::Platform::Kugou,
            "酷狗请求失败 (20017): 平台拒绝请求"
        ));
        assert!(platforms::login_status::is_auth_error(
            platforms::Platform::Kugou,
            "酷狗请求失败 (20018): 平台拒绝请求"
        ));
        assert!(!platforms::login_status::is_auth_error(
            platforms::Platform::Kugou,
            "酷狗请求失败 (20028): 本次请求需要验证"
        ));
    }
}
