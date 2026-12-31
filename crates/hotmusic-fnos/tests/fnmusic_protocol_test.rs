//! 飞牛音乐 (`trim.music`) 代理协议与桌面网关设置接口端到端集成测试。

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use hotdownloader_core::task::contract::QualityItem;
use hotmusic_fnos::admin_api::handle_admin_request;
use hotmusic_fnos::fnmusic_proxy::{handle_proxy_request, serve_local_file_with_range};
use hotmusic_fnos::recommend::{
    today_date_cn, DailyRecommendBundle, DAILY_PLAYLIST_GUID, DOWNLOAD_PLAYLIST_GUID,
};
use hotmusic_fnos::registry::{make_disguised_guid, OnlineTrackEntry};
use hotmusic_fnos::runtime::{AppRuntime, OnlineSearchBackend, RawPlatformSearchPage};
use hotmusic_fnos::upstream::{UpstreamClient, UpstreamEndpoint};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};

async fn spawn_mock_trim_music() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let payload = if path.starts_with("/music/api/v1/search/track") {
                        json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "list": [{
                                    "guid": "11112222333344445555666677778888",
                                    "title": "本地曲库已有歌曲",
                                    "artist": "本地歌手"
                                }],
                                "total": 1
                            }
                        })
                    } else if path == "/music/api/v1/shared-library/scan"
                        || path == "/music/api/v1/shared-library/scan-all"
                    {
                        json!({ "code": 0, "msg": "scan_ok", "data": {} })
                    } else if path.starts_with("/music/api/v1/playlist/list") {
                        json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "list": [{
                                    "guid": "aaaa1111bbbb2222cccc3333dddd4444",
                                    "name": "car",
                                    "trackCount": 1
                                }],
                                "total": 1
                            }
                        })
                    } else if path.starts_with("/music/api/v1/track/playlist-detail/list") {
                        json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "list": [{
                                    "guid": "11112222333344445555666677778888",
                                    "title": "本地车载曲目"
                                }],
                                "total": 1
                            }
                        })
                    } else if path == "/music/api/v1/favorite-track/list" {
                        json!({ "code": 0, "msg": "ok", "data": { "list": [], "total": 0 } })
                    } else {
                        json!({ "code": 0, "msg": "upstream_passthrough", "path": path })
                    };
                    let bytes = serde_json::to_vec(&payload).unwrap();
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(bytes)))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });
    addr
}

async fn send_http(addr: &str, method: Method, uri: &str, body: Option<Value>, extra_hdr: Option<(&str, &str)>) -> (StatusCode, Value) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let raw = body.map(|v| serde_json::to_vec(&v).unwrap()).unwrap_or_default();
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    if !raw.is_empty() {
        builder = builder
            .header("content-type", "application/json")
            .header("content-length", raw.len().to_string());
    }
    if let Some((k, v)) = extra_hdr {
        builder = builder.header(k, v);
    }
    let req = builder.body(Full::new(Bytes::from(raw))).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, val)
}

#[tokio::test]
async fn admin_settings_and_fnmusic_proxy_contract_work_end_to_end() {
    let tmp_root = std::env::temp_dir().join(format!("hotmusic_fnos_test_{:x}", rand::random::<u64>()));
    let data_dir = tmp_root.join("data");
    let custom_save_dir = tmp_root.join("nas_music_lib");
    std::fs::create_dir_all(&custom_save_dir).unwrap();

    let upstream_addr = spawn_mock_trim_music().await;
    let upstream = Arc::new(UpstreamClient::new(Some(UpstreamEndpoint::Tcp(upstream_addr))));
    let runtime = AppRuntime::start(data_dir.clone(), upstream).unwrap();

    // 启动代理与管理测试服务
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap().to_string();
    let rt_p = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = proxy_listener.accept().await else { break };
            let rt_c = rt_p.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_proxy_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap().to_string();
    let rt_a = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = admin_listener.accept().await else { break };
            let rt_c = rt_a.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_admin_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    // 1. 验证初始默认状态：默认音源仅为酷我，每日推荐未登录三家前为空且不注入飞牛歌单，下载后自动清空记录默认开启
    let (st_init, init_cfg) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/settings",
        None,
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_init, StatusCode::OK);
    assert_eq!(init_cfg["settings"]["enabledPlatforms"], json!(["kuwo"]));
    assert_eq!(init_cfg["settings"]["dailyRecommendPlatform"], "");
    assert_eq!(init_cfg["settings"]["clearAfterDownload"], true);
    assert!(init_cfg["settings"]["qualityDowngradeOrder"].as_array().unwrap().len() >= 19);
    assert_eq!(init_cfg["settings"]["excludedExtensions"], json!([]));

    let (_, st_status_json) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/status",
        None,
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    let ext_list = st_status_json["audioExtensions"].as_array().unwrap();
    assert!(ext_list.contains(&json!("flac")) && ext_list.contains(&json!("ape")) && ext_list.contains(&json!("mp3")));

    // 尝试排除全部主输出音频后缀时应被 400 拦截
    let (st_exclude_all, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(json!({
            "saveDir": custom_save_dir.to_string_lossy(),
            "enabledPlatforms": ["kuwo"],
            "excludedExtensions": ["flac", "ape", "wav", "mp3", "ogg", "m4a", "aac", "wma"]
        })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_exclude_all, StatusCode::BAD_REQUEST);

    let save_dir_str = custom_save_dir.to_string_lossy().to_string();

    // 未认证登录网易云前，尝试启用网易云搜索或选为每日推荐均应被 400 拒绝
    let (st_unauth_src, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(json!({
            "saveDir": save_dir_str,
            "enabledPlatforms": ["netease"]
        })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_unauth_src, StatusCode::BAD_REQUEST);

    // 每日推荐只允许三家，选酷我也应被 400 拒绝
    let (st_kuwo_daily, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(json!({
            "saveDir": save_dir_str,
            "enabledPlatforms": ["kuwo"],
            "dailyRecommendPlatform": "kuwo"
        })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_kuwo_daily, StatusCode::BAD_REQUEST);

    // 未登录三家前，飞牛歌单列表不应出现每日推荐空歌单
    let (_, plist_before_auth) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/playlist/list",
        None,
        None,
    )
    .await;
    let before_guids: Vec<&str> = plist_before_auth["data"]["list"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["guid"].as_str())
        .collect();
    assert!(!before_guids.contains(&DAILY_PLAYLIST_GUID));

    // 模拟网易云完成认证登录（写入含 MUSIC_U 的凭据文件）
    std::fs::write(
        data_dir.join("netease-credentials.json"),
        r#"{"cookie":"MUSIC_U=test_authenticated_token"}"#,
    )
    .unwrap();

    // 认证后，配置单一/多音源及选定网易云每日推荐均可正常保存（此处暂将 clearAfterDownload 设为 false 以便后续验证手动同步清空）
    let (st, updated) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(json!({
            "saveDir": save_dir_str,
            "defaultQuality": "flac",
            "autoDowngrade": true,
            "clearAfterDownload": false,
            "enabledPlatforms": ["netease"],
            "saveOnFavorite": true,
            "saveOnPlay": false,
            "enableDownloadPlaylist": true,
            "saveOnAddToPlaylist": false,
            "dailyRecommendEnabled": true,
            "dailyRecommendPlatform": "netease",
            "showSourcePrefix": true,
            "namingTemplate": "{artist} - {song}",
            "writeMetadata": true,
            "downloadLrc": true,
            "duplicateStrategy": "cancel",
            "maxConcurrent": 4
        })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(updated["settings"]["defaultQuality"], "flac");
    assert_eq!(updated["settings"]["saveDir"], save_dir_str);
    assert_eq!(updated["settings"]["enabledPlatforms"], json!(["netease"]));
    assert_eq!(updated["settings"]["dailyRecommendPlatform"], "netease");
    assert_eq!(updated["settings"]["saveOnPlay"], false);
    assert_eq!(updated["settings"]["clearAfterDownload"], false);

    // 非管理员请求管理接口应被 403 拦截
    let (st_forbidden, _) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/settings",
        None,
        Some(("x-trim-isadmin", "false")),
    )
    .await;
    assert_eq!(st_forbidden, StatusCode::FORBIDDEN);

    // 2. 注入一首模拟在线曲目到注册表，验证飞牛音乐 metadata / 收藏 / 本地曲目透传契约
    let guid = make_disguised_guid("kuwo", "998877");
    runtime.registry.upsert_many([OnlineTrackEntry {
        guid: guid.clone(),
        platform: "kuwo".into(),
        song_id: 998877,
        song_mid: "998877".into(),
        media_mid: "998877".into(),
        title: "测试无损曲目".into(),
        artist: "测试歌手".into(),
        artists: vec![],
        album: "测试专辑".into(),
        duration_s: 240,
        cover_url: String::new(),
        qualities: vec![QualityItem {
            quality: "臻品母带".into(),
            filename: "20900.mflac".into(),
            size: 88_000_000,
        }],
        top_quality: "臻品母带".into(),
        is_favorite: false,
        saved_path: None,
        updated_at: 1000,
    }]);

    // 在线 GUID 元数据应直接由扩展构造（含 genres 数组与 album 对象）
    let (st_meta, meta_json) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/track/metadata?guid={guid}"),
        None,
        None,
    )
    .await;
    assert_eq!(st_meta, StatusCode::OK);
    assert_eq!(meta_json["code"], 0);
    assert_eq!(meta_json["data"]["track"]["title"], "测试无损曲目");
    assert!(meta_json["data"]["track"]["genres"].is_array());
    assert!(meta_json["data"]["track"]["album"].is_object());

    // 官方本地曲目 GUID 请求应 100% 无损透传给上游 trim-music
    let (st_local, local_json) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/track/metadata?guid=11112222333344445555666677778888",
        None,
        None,
    )
    .await;
    assert_eq!(st_local, StatusCode::OK);
    assert_eq!(local_json["msg"], "upstream_passthrough");

    // 播放队列批量添加（无 playlistGUID）对在线曲目平滑返回成功且不创建落盘任务
    let (st_pl, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({ "trackGUIDs": [guid] })),
        None,
    )
    .await;
    assert_eq!(st_pl, StatusCode::OK);
    assert!(runtime.tasks.list().is_empty(), "加入播放列表不应触发落盘下载");

    // 2.2 验证每日推荐歌单注入、自建歌单（如 car）添加在线曲目与「⬇ 下载无损到曲库」投递触发下载
    let (today_ymd, _) = today_date_cn();
    let tracked_entry = runtime.registry.get(&guid).unwrap();
    runtime.playlists.set_cached_daily(DailyRecommendBundle {
        day: today_ymd,
        requested_platform: "netease".into(),
        resolved_platform: "netease".into(),
        personalized: true,
        source_label: "网易云音乐 · 私人每日推荐".into(),
        updated_at: 1000,
        tracks: vec![tracked_entry],
    });

    // 把在线歌曲添加进用户自建歌单 `car`，应写入附加表且不触发下载（saveOnAddToPlaylist=false）
    let (st_car_add, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({
            "playlistGUID": "aaaa1111bbbb2222cccc3333dddd4444",
            "trackGUIDs": [guid]
        })),
        Some(("x-trim-music-temp-token", "test-token")),
    )
    .await;
    assert_eq!(st_car_add, StatusCode::OK);
    assert!(runtime.tasks.list().is_empty());

    // 查询歌单列表：应依次包含「每日推荐」、「⬇ 下载无损到曲库」以及曲目数已 +1 的 `car`
    let (st_plist, plist_json) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/playlist/list",
        None,
        None,
    )
    .await;
    assert_eq!(st_plist, StatusCode::OK);
    let pl_arr = plist_json["data"]["list"].as_array().unwrap();
    assert_eq!(pl_arr.len(), 3);
    assert_eq!(pl_arr[0]["guid"], DAILY_PLAYLIST_GUID);
    assert_eq!(pl_arr[0]["trackCount"], 1);
    assert_eq!(pl_arr[1]["guid"], DOWNLOAD_PLAYLIST_GUID);
    assert_eq!(pl_arr[2]["name"], "car");
    assert_eq!(pl_arr[2]["trackCount"], 2);

    // 打开每日推荐曲目列表（飞牛客户端默认传 page=1&size=-1）
    let (st_daily_tracks, daily_tracks_json) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/track/playlist-detail/list?playlistGUID={DAILY_PLAYLIST_GUID}&page=1&size=-1"),
        None,
        None,
    )
    .await;
    assert_eq!(st_daily_tracks, StatusCode::OK);
    assert_eq!(daily_tracks_json["data"]["total"], 1);
    assert_eq!(daily_tracks_json["data"]["list"][0]["guid"], guid);

    // 验证管理端 /api/daily-recommend 接口与虚拟歌单封面 /static/cover?coverId=DAILY_PLAYLIST_GUID
    let (st_admin_daily, admin_daily_json) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/daily-recommend",
        None,
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_admin_daily, StatusCode::OK);
    assert_eq!(admin_daily_json["resolvedPlatform"], "netease");
    assert_eq!(admin_daily_json["tracks"].as_array().unwrap().len(), 1);

    let (st_pl_cover, _) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/static/cover?coverId={DOWNLOAD_PLAYLIST_GUID}"),
        None,
        None,
    )
    .await;
    assert_eq!(st_pl_cover, StatusCode::OK);

    // 打开自建歌单 `car` 曲目列表：本地曲目 + 在线曲目融合展示
    let (st_car_tracks, car_tracks_json) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/track/playlist-detail/list?playlistGUID=aaaa1111bbbb2222cccc3333dddd4444&page=1&size=-1",
        None,
        None,
    )
    .await;
    assert_eq!(st_car_tracks, StatusCode::OK);
    assert_eq!(car_tracks_json["data"]["total"], 2);

    // 在飞牛音乐内点「添加到歌单 → ⬇ 下载无损到曲库」，应立即创建无损下载任务并记录到下载歌单！
    let (st_dl_pl, dl_pl_json) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({
            "playlistGUID": DOWNLOAD_PLAYLIST_GUID,
            "trackGUIDs": [guid]
        })),
        None,
    )
    .await;
    assert_eq!(st_dl_pl, StatusCode::OK);
    assert_eq!(dl_pl_json["data"]["enqueued"], 1);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!runtime.tasks.list().is_empty(), "投递至下载歌单应立即创建下载落盘任务");

    // 验证清空下载记录时同步清空飞牛「⬇ 下载无损到曲库」歌单内的记录
    // 等待模拟曲目任务因无效模拟文件名结束（进入 Error）后执行 clear-completed
    for _ in 0..30 {
        if runtime
            .tasks
            .list()
            .iter()
            .all(|t| matches!(t.status, hotdownloader_core::task::contract::TaskStatus::Completed | hotdownloader_core::task::contract::TaskStatus::Error))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (st_clear, clear_json) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/tasks/clear-completed",
        Some(json!({})),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_clear, StatusCode::OK);
    assert_eq!(clear_json["removedFeiniuRecords"], 1);
    let (_, dl_detail_after_clear) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/playlist/detail?guid={DOWNLOAD_PLAYLIST_GUID}"),
        None,
        None,
    )
    .await;
    assert_eq!(dl_detail_after_clear["data"]["trackCount"], 0, "清空记录后飞牛下载歌单记录也必须归零");

    // 2.5 验证飞牛音乐点击「下载」(download/track/transcode/prepare -> status) 与「收藏」(favorite-track/create -> list)
    let (st_dl, dl_json) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/download/track/transcode/prepare",
        Some(json!({ "trackGUID": guid, "quality": "original" })),
        None,
    )
    .await;
    assert_eq!(st_dl, StatusCode::OK);
    let download_id = dl_json["data"]["downloadId"].as_str().unwrap().to_string();
    assert!(download_id.starts_with("hotdl_"));

    let (st_dl_stat, stat_json) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/download/track/transcode/status?downloadId={download_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(st_dl_stat, StatusCode::OK);
    assert_eq!(stat_json["code"], 0);

    let (st_fav, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/favorite-track/create",
        Some(json!({ "trackGUID": guid })),
        None,
    )
    .await;
    assert_eq!(st_fav, StatusCode::OK);

    let (st_fav_list, fav_list_json) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/favorite-track/list",
        None,
        None,
    )
    .await;
    assert_eq!(st_fav_list, StatusCode::OK);
    assert_eq!(fav_list_json["data"]["total"], 1);
    assert_eq!(fav_list_json["data"]["list"][0]["guid"], guid);

    // 2.6 验证自定义降级顺序与排除指定后缀：当排除 .mp3 时，仅含 .mp3 的歌曲在每日推荐与下载中均被自动排除
    let mp3_only_guid = make_disguised_guid("kuwo", "112233");
    let mp3_only_entry = OnlineTrackEntry {
        guid: mp3_only_guid.clone(),
        platform: "kuwo".into(),
        song_id: 112233,
        song_mid: "112233".into(),
        media_mid: "112233".into(),
        title: "仅有损曲目".into(),
        artist: "测试歌手".into(),
        artists: vec![],
        album: "测试专辑".into(),
        duration_s: 180,
        cover_url: String::new(),
        qualities: vec![QualityItem {
            quality: "320kmp3".into(),
            filename: "320.mp3".into(),
            size: 8_000_000,
        }],
        top_quality: "320kmp3".into(),
        is_favorite: false,
        saved_path: None,
        updated_at: 1000,
    };
    runtime.registry.upsert_many([mp3_only_entry.clone()]);
    let (today_ymd2, _) = today_date_cn();
    runtime.playlists.set_cached_daily(DailyRecommendBundle {
        day: today_ymd2,
        requested_platform: "netease".into(),
        resolved_platform: "netease".into(),
        personalized: true,
        source_label: "网易云音乐 · 私人每日推荐".into(),
        updated_at: 1000,
        tracks: vec![runtime.registry.get(&guid).unwrap(), mp3_only_entry],
    });

    let (st_custom_order, saved_custom) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(json!({
            "saveDir": save_dir_str,
            "defaultQuality": "hires",
            "autoDowngrade": true,
            "qualityDowngradeOrder": ["hires", "flac", "臻品母带", "超清母带", "320kmp3"],
            "disabledQualities": ["沉浸环绕声", "臻品全景声"],
            "excludedExtensions": [".mp3", "ape"],
            "enabledPlatforms": ["netease"],
            "dailyRecommendEnabled": true,
            "dailyRecommendPlatform": "netease"
        })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_custom_order, StatusCode::OK);
    assert_eq!(saved_custom["settings"]["qualityDowngradeOrder"][0], "hires");
    assert_eq!(saved_custom["settings"]["qualityDowngradeOrder"][1], "flac");
    assert_eq!(saved_custom["settings"]["qualityDowngradeOrder"][2], "臻品母带");
    assert_eq!(saved_custom["settings"]["excludedExtensions"], json!(["mp3", "ape"]));

    // 每日推荐中仅含 .mp3 的歌曲应已被排除，只剩无损曲目 `guid`
    let (_, filtered_daily) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/track/playlist-detail/list?playlistGUID={DAILY_PLAYLIST_GUID}&page=1&size=-1"),
        None,
        None,
    )
    .await;
    assert_eq!(filtered_daily["data"]["total"], 1);
    assert_eq!(filtered_daily["data"]["list"][0]["guid"], guid);

    // 直接请求保存仅含 .mp3 的曲目也应被拒绝跳过，不落盘污染曲库
    let (st_save_mp3, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/save",
        Some(json!({ "guid": mp3_only_guid })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_save_mp3, StatusCode::BAD_REQUEST);

    // 2.7 验证退出认证登录后，音源配置自动回退默认酷我、每日推荐平台自动清空
    let (st_logout, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/login/netease",
        Some(json!({ "action": "logout" })),
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_logout, StatusCode::OK);
    let (_, after_logout_cfg) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/settings",
        None,
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(after_logout_cfg["settings"]["enabledPlatforms"], json!(["kuwo"]));
    assert_eq!(after_logout_cfg["settings"]["dailyRecommendPlatform"], "");

    // 3. 验证本地音频文件 Range 206 分片读取
    let sample_audio = tmp_root.join("sample.flac");
    std::fs::write(&sample_audio, b"fLaC0123456789ABCDEF").unwrap();
    let range_resp = serve_local_file_with_range(
        &sample_audio,
        Some("bytes=4-9"),
        false,
        Some("测试歌手 - 测试无损曲目.flac"),
    )
    .await;
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_resp.headers().get("content-range").unwrap(),
        "bytes 4-9/20"
    );
    let range_bytes = range_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&range_bytes[..], b"012345");

    // 4. 验证核心 TaskRules 自定义降级顺序、跳过禁用档位及排除后缀（含 .mgg -> .ogg / .mflac -> .flac 解密映射）
    {
        use hotdownloader_core::task::rules::TaskRules;
        let candidates = vec![
            QualityItem {
                quality: "hires".into(),
                filename: "RSM1abc.mflac".into(),
                size: 50,
            },
            QualityItem {
                quality: "ape".into(),
                filename: "A000abc.ape".into(),
                size: 35,
            },
            QualityItem {
                quality: "192kogg".into(),
                filename: "O6M0abc.mgg".into(),
                size: 10,
            },
            QualityItem {
                quality: "320kmp3".into(),
                filename: "M800abc.mp3".into(),
                size: 12,
            },
        ];
        let rules = TaskRules::from_settings(&json!({
            "qualityDowngradeOrder": ["臻品母带", "hires", "ape", "192kogg", "320kmp3"],
            "disabledQualities": ["hires"],
            "excludedExtensions": ["ape", "ogg"]
        }));
        let picked = rules.initial_quality("臻品母带", &candidates).unwrap();
        assert_eq!(picked.quality, "320kmp3");

        let rules_no_mflac = TaskRules::from_settings(&json!({
            "excludedExtensions": ["mflac"]
        }));
        assert!(rules_no_mflac.initial_quality("hires", &candidates[..1]).is_none());
    }

    // 5. 验证管理页「在线搜歌」分页 + 飞牛音乐本地优先深分页 + 飞牛网页版无参单次上限
    {
        struct MockPagedSearchBackend {
            total_songs: u32,
            calls: std::sync::Mutex<Vec<(String, String, u32, u32)>>,
        }

        impl OnlineSearchBackend for MockPagedSearchBackend {
            fn search_page(
                &self,
                platform: String,
                _separator: String,
                keyword: String,
                page: u32,
                limit: u32,
                _netease_cookie: String,
            ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((platform.clone(), keyword.clone(), page, limit));
                let total = self.total_songs;
                let start = page.saturating_sub(1).saturating_mul(limit);
                let end = start.saturating_add(limit).min(total);
                let mut songs = Vec::new();
                for idx in start..end {
                    let seq = idx + 1;
                    songs.push(json!({
                        "id": 800000 + seq,
                        "mid": format!("mock_{platform}_{seq}"),
                        "mediaMid": format!("mock_{platform}_{seq}"),
                        "title": format!("{keyword} #{seq}"),
                        "artist": "测试歌手",
                        "artists": [{ "id": "1", "name": "测试歌手" }],
                        "album": "分页专辑",
                        "duration": 215,
                        "coverUrl": "",
                        "qualities": [{
                            "quality": "flac",
                            "filename": format!("track_{seq}.flac"),
                            "size": 32_000_000u64
                        }]
                    }));
                }
                let has_more = end < total;
                Box::pin(async move {
                    Ok(RawPlatformSearchPage {
                        songs,
                        has_more,
                        total: Some(u64::from(total)),
                    })
                })
            }
        }

        // 先恢复酷我默认音源并清空排除后缀
        let (st_reset, reset_cfg) = send_http(
            &admin_addr,
            Method::POST,
            "/app/hotmusic-fnos/api/settings",
            Some(json!({
                "saveDir": save_dir_str,
                "enabledPlatforms": ["kuwo"],
                "excludedExtensions": [],
                "feiniuSearchDeepPage": true,
                "feiniuSearchResultLimit": 60
            })),
            Some(("x-trim-isadmin", "true")),
        )
        .await;
        assert_eq!(st_reset, StatusCode::OK);
        assert_eq!(reset_cfg["settings"]["feiniuSearchDeepPage"], true);
        assert_eq!(reset_cfg["settings"]["feiniuSearchResultLimit"], 60);

        let mock_backend = Arc::new(MockPagedSearchBackend {
            total_songs: 75,
            calls: std::sync::Mutex::new(Vec::new()),
        });
        runtime.set_search_backend(mock_backend.clone());

        // 5.1 管理端 /api/test/search 逐页拉取（pageSize=20，共 75 首 -> 20 + 20 + 20 + 15 = 4 页）
        let mut admin_seen_guids = Vec::new();
        for expected_page in 1..=4 {
            let (st_s, s_json) = send_http(
                &admin_addr,
                Method::POST,
                "/app/hotmusic-fnos/api/test/search",
                Some(json!({
                    "keyword": "甘心情愿",
                    "platform": "kuwo",
                    "page": expected_page,
                    "pageSize": 20,
                    "refresh": expected_page == 1
                })),
                Some(("x-trim-isadmin", "true")),
            )
            .await;
            assert_eq!(st_s, StatusCode::OK);
            assert_eq!(s_json["page"], expected_page);
            assert_eq!(s_json["pageSize"], 20);
            assert_eq!(s_json["totalHint"], 75);
            let tracks = s_json["tracks"].as_array().unwrap();
            if expected_page < 4 {
                assert_eq!(tracks.len(), 20);
                assert_eq!(s_json["hasMore"], true);
            } else {
                assert_eq!(tracks.len(), 15);
                assert_eq!(s_json["hasMore"], false);
                assert_eq!(s_json["loadedTotal"], 75);
                assert_eq!(s_json["loadedPages"], 4);
            }
            for t in tracks {
                let g = t["guid"].as_str().unwrap().to_string();
                assert!(!admin_seen_guids.contains(&g), "管理页跨页不得出现重复曲目");
                admin_seen_guids.push(g);
            }
        }
        assert_eq!(admin_seen_guids.len(), 75);

        // 5.2 飞牛音乐显式分页 /music/api/v1/search/track?q=分页曲&page=1..5&size=20
        // 上游本地返回 1 首（越界页仍重复回声该 1 首）+ 在线 75 首 = 全局共 76 首，严格跨页零重复
        let mut fn_seen_guids = Vec::new();
        for p in 1..=5 {
            let (st_fn, fn_json) = send_http(
                &proxy_addr,
                Method::GET,
                &format!("/music/api/v1/search/track?q=%E5%88%86%E9%A1%B5%E6%9B%B2&page={p}&size=20"),
                None,
                None,
            )
            .await;
            assert_eq!(st_fn, StatusCode::OK);
            let list = fn_json["data"]["list"].as_array().unwrap();
            let reported_total = fn_json["data"]["total"].as_u64().unwrap() as usize;
            match p {
                1 => {
                    assert_eq!(list.len(), 20);
                    assert_eq!(list[0]["guid"], "11112222333344445555666677778888");
                    assert!(reported_total > 20, "第 1 页 total 必须大于 page*size 以触发飞牛翻页");
                }
                2 | 3 => {
                    assert_eq!(list.len(), 20);
                    assert!(reported_total > p * 20, "中间页 total 必须大于 page*size");
                }
                4 => {
                    assert_eq!(list.len(), 16); // 1 本地 + 75 在线 = 76，第 4 页余 16 首
                    assert_eq!(reported_total, 76);
                }
                _ => {
                    assert!(list.is_empty());
                    assert_eq!(reported_total, 76);
                }
            }
            for item in list {
                let g = item["guid"].as_str().unwrap().to_string();
                assert!(!fn_seen_guids.contains(&g), "飞牛分页第 {p} 页出现重复 GUID: {g}");
                fn_seen_guids.push(g);
            }
        }
        assert_eq!(fn_seen_guids.len(), 76);

        // 5.3 飞牛音乐网页版无参单曲搜索 /music/api/v1/search/track?q=网页单次（按 feiniuSearchResultLimit=45 一次聚合返回 45 首）
        let (st_lim, _) = send_http(
            &admin_addr,
            Method::POST,
            "/app/hotmusic-fnos/api/settings",
            Some(json!({
                "saveDir": save_dir_str,
                "enabledPlatforms": ["kuwo"],
                "feiniuSearchDeepPage": true,
                "feiniuSearchResultLimit": 45
            })),
            Some(("x-trim-isadmin", "true")),
        )
        .await;
        assert_eq!(st_lim, StatusCode::OK);

        let (st_web, web_json) = send_http(
            &proxy_addr,
            Method::GET,
            "/music/api/v1/search/track?q=%E7%BD%91%E9%A1%B5%E5%8D%95%E6%AC%A1",
            None,
            None,
        )
        .await;
        assert_eq!(st_web, StatusCode::OK);
        assert_eq!(web_json["data"]["list"].as_array().unwrap().len(), 45);
        assert_eq!(web_json["data"]["total"], 45);

        // 飞牛网页版通过 `关键词 @2` 语法快捷获取第 2 页（余下 31 首：总 76 首 - 第 1 页 45 首 = 31 首，且与第 1 页零重复）
        let (st_web_p2, web_p2_json) = send_http(
            &proxy_addr,
            Method::GET,
            "/music/api/v1/search/track?q=%E7%BD%91%E9%A1%B5%E5%8D%95%E6%AC%A1%20%402",
            None,
            None,
        )
        .await;
        assert_eq!(st_web_p2, StatusCode::OK);
        let p1_guids: Vec<&str> = web_json["data"]["list"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["guid"].as_str())
            .collect();
        let p2_list = web_p2_json["data"]["list"].as_array().unwrap();
        assert_eq!(p2_list.len(), 31);
        assert_eq!(web_p2_json["data"]["total"], 31);
        for item in p2_list {
            let g = item["guid"].as_str().unwrap();
            assert!(!p1_guids.contains(&g), "@2 快捷翻页不应与第 1 页重复");
        }

        // 5.4 关闭飞牛深分页 (feiniuSearchDeepPage=false) 时：显式分页只使用首轮 30 首在线池，不向音源发第 2 轮请求
        let _ = send_http(
            &admin_addr,
            Method::POST,
            "/app/hotmusic-fnos/api/settings",
            Some(json!({
                "saveDir": save_dir_str,
                "enabledPlatforms": ["kuwo"],
                "feiniuSearchDeepPage": false,
                "feiniuSearchResultLimit": 45
            })),
            Some(("x-trim-isadmin", "true")),
        )
        .await;
        mock_backend.calls.lock().unwrap().clear();

        let (_, shallow_p1) = send_http(
            &proxy_addr,
            Method::GET,
            "/music/api/v1/search/track?q=%E6%B5%85%E5%88%86%E9%A1%B5&page=1&size=20",
            None,
            None,
        )
        .await;
        let (_, shallow_p2) = send_http(
            &proxy_addr,
            Method::GET,
            "/music/api/v1/search/track?q=%E6%B5%85%E5%88%86%E9%A1%B5&page=2&size=20",
            None,
            None,
        )
        .await;
        let (_, shallow_p3) = send_http(
            &proxy_addr,
            Method::GET,
            "/music/api/v1/search/track?q=%E6%B5%85%E5%88%86%E9%A1%B5&page=3&size=20",
            None,
            None,
        )
        .await;
        assert_eq!(shallow_p1["data"]["list"].as_array().unwrap().len(), 20);
        assert_eq!(shallow_p2["data"]["list"].as_array().unwrap().len(), 11); // 1 本地 + 30 首轮在线 = 31，第 2 页剩 11 首
        assert!(shallow_p3["data"]["list"].as_array().unwrap().is_empty());
        assert_eq!(mock_backend.calls.lock().unwrap().len(), 1, "深分页关闭时只应请求上游第 1 轮");
    }

    let _ = std::fs::remove_dir_all(tmp_root);
}

#[tokio::test]
async fn runtime_recovers_from_corrupted_json_and_serves_gateway_root_without_502() {
    let tmp_root =
        std::env::temp_dir().join(format!("hotmusic_fnos_recover_{:x}", rand::random::<u64>()));
    let data_dir = tmp_root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    // 写入损坏的 fnos-settings.json（含非法反斜杠转义）与截断的 tasks.json，模拟历史异常配置
    std::fs::write(
        data_dir.join("fnos-settings.json"),
        r#"{ "saveDir": "C:\Broken\Escape", "enabledPlatforms": ["kuwo" }"#,
    )
    .unwrap();
    std::fs::write(data_dir.join("tasks.json"), b"{corrupted-tasks").unwrap();

    let upstream = Arc::new(UpstreamClient::new(None));
    let runtime = AppRuntime::start(data_dir.clone(), upstream)
        .expect("损坏配置文件应自动备份并恢复默认启动，绝不崩溃退出");

    assert!(
        data_dir.join("fnos-settings.json.bak").is_file(),
        "损坏的 fnos-settings.json 应被自动备份为 .bak"
    );
    assert!(
        data_dir.join("tasks.json.bak").is_file(),
        "损坏的 tasks.json 应被自动备份为 .bak"
    );

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap().to_string();
    let rt_a = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = admin_listener.accept().await else {
                break;
            };
            let rt_c = rt_a.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(s),
                        service_fn(move |r| handle_admin_request(r, rt_c.clone())),
                    )
                    .await;
            });
        }
    });

    // 验证不带尾斜杠 `/app/hotmusic-fnos` 与带尾斜杠 `/app/hotmusic-fnos/` 均能正常返回管理页 200 OK
    for uri in ["/app/hotmusic-fnos", "/app/hotmusic-fnos/"] {
        let stream = TcpStream::connect(&admin_addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let html = String::from_utf8_lossy(
            &resp.into_body().collect().await.unwrap().to_bytes(),
        )
        .to_string();
        assert!(html.contains("function resolveAppUrl("));
    }

    // 未配置每日推荐时应返回 400 Bad Request JSON，不返回 502 Bad Gateway 防止被外层网关拦截成错误页
    let (st_daily, daily_err) = send_http(
        &admin_addr,
        Method::GET,
        "/app/hotmusic-fnos/api/daily-recommend",
        None,
        Some(("x-trim-isadmin", "true")),
    )
    .await;
    assert_eq!(st_daily, StatusCode::BAD_REQUEST);
    assert_eq!(daily_err["code"], -1);

    let _ = std::fs::remove_dir_all(tmp_root);
}

#[tokio::test]
async fn lx_custom_sources_and_http_api_unlock_platforms_and_downgrade_download() {
    let tmp_root =
        std::env::temp_dir().join(format!("hotmusic_fnos_lx_e2e_{:x}", rand::random::<u64>()));
    let data_dir = tmp_root.join("data");
    let save_dir = tmp_root.join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    // 1. 启动本地模拟音频 CDN 与洛雪/第三方 HTTP 解析后端服务
    let mock_lx_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_lx_addr = mock_lx_server.local_addr().unwrap().to_string();
    let mock_lx_addr_bg = mock_lx_addr.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = mock_lx_server.accept().await else {
                break;
            };
            let addr_inner = mock_lx_addr_bg.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let addr_i = addr_inner.clone();
                    async move {
                        let p = req.uri().path().to_string();
                        if p == "/resolve" {
                            let body = json!({
                                "code": 0,
                                "url": format!("http://{addr_i}/audio/resolved_24bit.flac")
                            });
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
                                    .unwrap(),
                            );
                        }
                        if p.starts_with("/http-url/") {
                            let key_ok = req
                                .headers()
                                .get("x-request-key")
                                .and_then(|v| v.to_str().ok())
                                == Some("my-secret");
                            if !key_ok {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::FORBIDDEN)
                                        .body(Full::new(Bytes::from_static(b"bad key")))
                                        .unwrap(),
                                );
                            }
                            let body = json!({
                                "data": { "url": format!("http://{addr_i}/audio/http_migu.flac") }
                            });
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
                                    .unwrap(),
                            );
                        }
                        let payload = b"FAKE_LOSSLESS_FLAC_PAYLOAD_BYTES".to_vec();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "audio/flac")
                                .header("content-length", payload.len().to_string())
                                .body(Full::new(Bytes::from(payload)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), svc)
                    .await;
            });
        }
    });

    // 2. 启动 AppRuntime 并注入离线搜索测试桩（覆盖 qqmusic 与 migu，含臻品母带 -> hires 降级候选）
    let upstream = Arc::new(UpstreamClient::new(None));
    let runtime = AppRuntime::start(data_dir.clone(), upstream).unwrap();

    struct CustomSearchStub;
    impl OnlineSearchBackend for CustomSearchStub {
        fn search_page(
            &self,
            platform: String,
            _separator: String,
            keyword: String,
            _page: u32,
            _limit: u32,
            _netease_cookie: String,
        ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>> {
            Box::pin(async move {
                let song = match platform.as_str() {
                    "qqmusic" => json!({
                        "id": 102065756,
                        "mid": "0039MnYb0qxYhV",
                        "mediaMid": "0039MnYb0qxYhV",
                        "title": format!("晴天 ({keyword})"),
                        "artist": "周杰伦",
                        "album": "叶惠美",
                        "duration": 269,
                        "coverUrl": "",
                        "qualities": [
                            { "quality": "臻品母带", "filename": "AIM00039MnYb0qxYhV.mflac", "size": 120_000_000 },
                            { "quality": "hires", "filename": "RSM10039MnYb0qxYhV.mflac", "size": 58_000_000 },
                            { "quality": "flac", "filename": "F0M00039MnYb0qxYhV.mflac", "size": 28_000_000 },
                            { "quality": "320kmp3", "filename": "M8000039MnYb0qxYhV.mp3", "size": 10_000_000 }
                        ]
                    }),
                    "migu" => json!({
                        "id": 1009012345,
                        "mid": "60054701923",
                        "mediaMid": "1009012345",
                        "title": format!("七里香 ({keyword})"),
                        "artist": "周杰伦",
                        "album": "七里香",
                        "duration": 299,
                        "coverUrl": "",
                        "qualities": [
                            { "quality": "hires", "filename": "60054701923_1009012345_hires.flac", "size": 61_000_000 },
                            { "quality": "flac", "filename": "60054701923_1009012345_flac.flac", "size": 31_000_000 }
                        ]
                    }),
                    _ => return Ok(RawPlatformSearchPage { songs: vec![], has_more: false, total: Some(0) }),
                };
                Ok(RawPlatformSearchPage {
                    songs: vec![song],
                    has_more: false,
                    total: Some(1),
                })
            })
        }
    }
    runtime.set_search_backend(Arc::new(CustomSearchStub));

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap().to_string();
    let rt_a = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = admin_listener.accept().await else {
                break;
            };
            let rt_c = rt_a.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(s),
                        service_fn(move |r| handle_admin_request(r, rt_c.clone())),
                    )
                    .await;
            });
        }
    });

    // 3. 导入前未登录 QQ / 咪咕时，尝试勾选 qqmusic / migu 应被拦截
    let mut cfg = runtime.env.get();
    cfg.save_dir = save_dir.to_string_lossy().to_string();
    cfg.write_metadata = false; // 测试使用合成字节流，跳过音频帧元数据解析
    cfg.clear_after_download = false;
    cfg.enabled_platforms = vec!["kuwo".into(), "qqmusic".into(), "migu".into()];
    assert!(runtime.update_settings(cfg.clone()).is_err());

    // 4. 通过管理接口导入洛雪 .js 自定义音源（支持 tx，最高 flac24bit）

    let lx_script = format!(
        r#"/**
 * @name 飞牛测试洛雪源
 * @version 1.2.0
 * @author FnTest
 */
const {{ EVENT_NAMES, on, send, request }} = globalThis.lx;
on(EVENT_NAMES.request, ({{ source, action, info }}) => {{
  if (action !== 'musicUrl') return Promise.reject(new Error('unsupported'));
  return new Promise((resolve, reject) => {{
    request('http://{mock_lx_addr}/resolve?src=' + source + '&mid=' + info.musicInfo.songmid + '&q=' + info.type, (err, resp) => {{
      if (err) return reject(err);
      resolve(resp.body.url);
    }});
  }});
}});
send(EVENT_NAMES.inited, {{
  status: true,
  sources: {{
    tx: {{ name: 'QQ音乐', type: 'music', actions: ['musicUrl'], qualitys: ['128k', '320k', 'flac', 'flac24bit'] }}
  }}
}});
"#
    );

    let (st_imp, imp_res) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/custom-sources/import-lx",
        Some(json!({ "script": lx_script })),
        None,
    )
    .await;
    assert_eq!(st_imp, StatusCode::OK, "import response: {imp_res}");
    let lx_id = imp_res["source"]["id"].as_str().unwrap().to_string();
    assert!(imp_res["supportedPlatforms"]["qqmusic"].is_array());

    // 5. 再添加一个第三方 HTTP API 音源解锁咪咕 (migu)
    let (st_http, http_res) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/custom-sources/upsert-http",
        Some(json!({
            "name": "自建咪咕解析接口",
            "urlTemplate": format!("http://{mock_lx_addr}/http-url/{{lx_source}}/{{copyright_id}}/{{lx_quality}}"),
            "method": "GET",
            "headers": { "X-Request-Key": "my-secret" },
            "platforms": ["migu"],
            "qualities": ["hires", "flac", "320kmp3"]
        })),
        None,
    )
    .await;
    assert_eq!(st_http, StatusCode::OK, "http source response: {http_res}");
    let http_id = http_res["source"]["id"].as_str().unwrap().to_string();
    assert!(http_res["supportedPlatforms"]["migu"].is_array());

    // 6. 验证两个自定义音源的一键「测速验证」接口均通过
    for sid in [&lx_id, &http_id] {
        let (st_test, test_res) = send_http(
            &admin_addr,
            Method::POST,
            &format!("/app/hotmusic-fnos/api/custom-sources/{sid}/test"),
            Some(json!({ "keyword": "周杰伦" })),
            None,
        )
        .await;
        assert_eq!(st_test, StatusCode::OK, "test source {sid} failed: {test_res}");
        assert_eq!(test_res["quality"], "hires");
    }

    // 7. 现在免登录勾选启用 qqmusic + migu 应成功保存，并可在管理端聚合搜索到两家曲目
    cfg.enabled_platforms = vec!["qqmusic".into(), "migu".into()];
    let (st_cfg, cfg_res) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(serde_json::to_value(&cfg).unwrap()),
        None,
    )
    .await;
    assert_eq!(st_cfg, StatusCode::OK, "save settings failed: {cfg_res}");

    let (st_srch, srch_res) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "测试无损", "page": 1, "pageSize": 20 })),
        None,
    )
    .await;
    assert_eq!(st_srch, StatusCode::OK);
    let tracks = srch_res["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 2);

    // 8. 验证首选音质「臻品母带」下载未登录 QQ 音乐歌曲时：
    //    洛雪源不支持母带档 -> 自动降级到 hires (flac24bit) -> 通过洛雪源下载落盘为 .flac！
    let qq_guid = tracks
        .iter()
        .find(|t| t["platform"] == "qqmusic")
        .and_then(|t| t["guid"].as_str())
        .unwrap();
    let (st_save, save_res) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/save",
        Some(json!({ "guid": qq_guid })),
        None,
    )
    .await;
    assert_eq!(st_save, StatusCode::OK, "save failed: {save_res}");
    let task_id = save_res["task"]["id"].as_str().unwrap().to_string();

    let mut finished_task = None;
    for _ in 0..60 {
        if let Some(t) = runtime.tasks.get(&task_id) {
            if matches!(
                t.status,
                hotdownloader_core::task::contract::TaskStatus::Completed
                    | hotdownloader_core::task::contract::TaskStatus::Error
            ) {
                finished_task = Some(t);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let done = finished_task.expect("下载任务应在超时前完成");
    assert_eq!(
        done.status,
        hotdownloader_core::task::contract::TaskStatus::Completed,
        "error: {:?}",
        done.error_msg
    );
    assert_eq!(done.quality, "hires", "应从臻品母带自动降级到洛雪支持的 hires (flac24bit)");
    let final_file = done.file_path.as_deref().unwrap();
    assert!(final_file.ends_with(".flac"));
    assert_eq!(
        std::fs::read(final_file).unwrap(),
        b"FAKE_LOSSLESS_FLAC_PAYLOAD_BYTES"
    );

    // 9. 移除两个自定义音源后，未登录的 qqmusic / migu 应自动回退至默认免登录 kuwo
    for sid in [&lx_id, &http_id] {
        let (st_del, _) = send_http(
            &admin_addr,
            Method::POST,
            &format!("/app/hotmusic-fnos/api/custom-sources/{sid}/remove"),
            Some(json!({})),
            None,
        )
        .await;
        assert_eq!(st_del, StatusCode::OK);
    }
    assert_eq!(runtime.env.get().enabled_platforms, vec!["kuwo".to_string()]);

    let _ = std::fs::remove_dir_all(tmp_root);
}

#[tokio::test]
async fn search_file_size_metadata_filter_toggle_and_custom_mb_work() {
    let tmp_root = std::env::temp_dir().join(format!("hotmusic_size_filter_test_{:x}", rand::random::<u64>()));
    let data_dir = tmp_root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let upstream = Arc::new(UpstreamClient::new(None));
    let runtime = AppRuntime::start(data_dir, upstream).unwrap();

    struct MixedBitrateSearchStub;
    impl OnlineSearchBackend for MixedBitrateSearchStub {
        fn search_page(
            &self,
            _platform: String,
            _separator: String,
            _keyword: String,
            page: u32,
            _limit: u32,
            _netease_cookie: String,
        ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>> {
            Box::pin(async move {
                if page > 1 {
                    return Ok(RawPlatformSearchPage {
                        songs: vec![],
                        has_more: false,
                        total: Some(3),
                    });
                }
                let songs = vec![
                    json!({
                        "mid": "kw_small_mp3",
                        "id": 10001,
                        "title": "仅压缩有损版",
                        "artist": "测试歌手",
                        "album": "测试专辑",
                        "duration": 240,
                        "qualities": [
                            { "quality": "320kmp3", "filename": "10001_320kmp3.mp3", "size": 9 * 1024 * 1024 }
                        ]
                    }),
                    json!({
                        "mid": "kw_std_flac_22m",
                        "id": 10002,
                        "title": "普通16bit无损版",
                        "artist": "测试歌手",
                        "album": "测试专辑",
                        "duration": 240,
                        "qualities": [
                            { "quality": "flac", "filename": "10002_flac.flac", "size": 22 * 1024 * 1024 },
                            { "quality": "320kmp3", "filename": "10002_320kmp3.mp3", "size": 9 * 1024 * 1024 }
                        ]
                    }),
                    json!({
                        "mid": "kw_hires_56m",
                        "id": 10003,
                        "title": "高码率24bit母带版",
                        "artist": "测试歌手",
                        "album": "测试专辑",
                        "duration": 240,
                        "qualities": [
                            { "quality": "hires", "filename": "10003_hires.flac", "size": 56 * 1024 * 1024 },
                            { "quality": "flac", "filename": "10003_flac.flac", "size": 24 * 1024 * 1024 },
                            { "quality": "320kmp3", "filename": "10003_320kmp3.mp3", "size": 9 * 1024 * 1024 }
                        ]
                    }),
                ];
                Ok(RawPlatformSearchPage {
                    songs,
                    has_more: false,
                    total: Some(3),
                })
            })
        }
    }
    runtime.set_search_backend(Arc::new(MixedBitrateSearchStub));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap().to_string();
    let rt_p = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = proxy_listener.accept().await else { break };
            let rt_c = rt_p.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_proxy_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap().to_string();
    let rt_a = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = admin_listener.accept().await else { break };
            let rt_c = rt_a.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_admin_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    // 1. 默认未开启大小过滤时：3 首全部返回
    let def_cfg = runtime.env.get();
    assert!(!def_cfg.search_size_filter_enabled);
    assert_eq!(def_cfg.search_min_size_mb, 30.0);

    let (st1, srch1) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "音质过滤测试", "page": 1, "pageSize": 20 })),
        None,
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(srch1["tracks"].as_array().unwrap().len(), 3);

    // 2. 开启大小过滤并配置阈值为 35 MB：仅保留 56 MB 的高码率 24bit 曲目（22 MB 普通 FLAC 与 9 MB MP3 被零耗时筛除）
    let mut cfg = runtime.env.get();
    cfg.search_size_filter_enabled = true;
    cfg.search_min_size_mb = 35.0;
    let (st_save1, saved_res1) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(serde_json::to_value(&cfg).unwrap()),
        None,
    )
    .await;
    assert_eq!(st_save1, StatusCode::OK);
    assert_eq!(saved_res1["settings"]["searchSizeFilterEnabled"], true);
    assert_eq!(saved_res1["settings"]["searchMinSizeMb"], 35.0);

    let (st2, srch2) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "音质过滤测试", "page": 1, "pageSize": 20 })),
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let tracks_35m = srch2["tracks"].as_array().unwrap();
    assert_eq!(tracks_35m.len(), 1);
    assert_eq!(tracks_35m[0]["title"], "高码率24bit母带版");
    assert_eq!(tracks_35m[0]["topQuality"], "hires");
    // 仍保留 320kmp3 档位供飞牛音乐轻量在线试听
    assert_eq!(tracks_35m[0]["qualities"].as_array().unwrap().len(), 3);

    // 飞牛音乐搜索代理接口 `/music/api/v1/search/track` 同步生效
    let (st_fn, fn_res) = send_http(
        &proxy_addr,
        Method::GET,
        "/music/api/v1/search/track?q=%E9%9F%B3%E8%B4%A8%E8%BF%87%E6%BB%A4%E6%B5%8B%E8%AF%95",
        None,
        None,
    )
    .await;
    assert_eq!(st_fn, StatusCode::OK);
    let fn_list = fn_res["data"]["list"].as_array().unwrap();
    assert_eq!(fn_list.len(), 1);
    assert!(fn_list[0]["title"].as_str().unwrap().contains("高码率24bit母带版"));

    // 3. 用户自定义调低阈值到 20 MB：22 MB 普通 FLAC 与 56 MB Hi-Res 均保留，9 MB MP3 仍被筛除
    cfg.search_min_size_mb = 20.0;
    let (st_save2, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(serde_json::to_value(&cfg).unwrap()),
        None,
    )
    .await;
    assert_eq!(st_save2, StatusCode::OK);

    let (_, srch3) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "音质过滤测试", "page": 1, "pageSize": 20 })),
        None,
    )
    .await;
    assert_eq!(srch3["tracks"].as_array().unwrap().len(), 2);

    // 4. 关闭大小过滤开关后：无需清空阈值配置，3 首全部恢复展示
    cfg.search_size_filter_enabled = false;
    let (st_save3, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(serde_json::to_value(&cfg).unwrap()),
        None,
    )
    .await;
    assert_eq!(st_save3, StatusCode::OK);

    let (_, srch4) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "音质过滤测试", "page": 1, "pageSize": 20 })),
        None,
    )
    .await;
    assert_eq!(srch4["tracks"].as_array().unwrap().len(), 3);

    let _ = std::fs::remove_dir_all(tmp_root);
}

#[tokio::test]
async fn custom_source_download_adapts_lossy_fallback_chunked_eof_and_failed_task_reenqueue() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SILENT_MP3: &[u8] =
        include_bytes!("../../../libs/um_crypto/um_audio/src/__fixtures__/ffmpeg_silent.mp3");

    let tmp_root =
        std::env::temp_dir().join(format!("hotmusic_custom_dl_{:x}", rand::random::<u64>()));
    let data_dir = tmp_root.join("data");
    let save_dir = tmp_root.join("music_lib");
    std::fs::create_dir_all(&save_dir).unwrap();

    // 启动模拟第三方自定义音源网关 + 音频分块流服务器：
    // - should_fail=true 时所有请求返回 503，模拟首次下载失败；
    // - should_fail=false 时：
    //   1) flac 请求返回无扩展名网关地址 /audio/flac_gate，但响应头 Content-Type: audio/mpeg（伪无损有损流），应触发自动降级至 320kmp3 且不残留 0 字节 .flac；
    //   2) 320k 请求返回无 Content-Length 的 Transfer-Encoding: chunked 真实 MP3 流（体积仅 8.5 KB，远小于元数据标称 11 MB），且校验下载请求未携带异站 y.qq.com Referer。
    let should_fail = Arc::new(AtomicBool::new(true));
    let audio_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let audio_addr = audio_listener.local_addr().unwrap();
    let fail_flag = should_fail.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = audio_listener.accept().await else {
                break;
            };
            let fail_c = fail_flag.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req_str = String::from_utf8_lossy(&buf);
                let first_line = req_str.lines().next().unwrap_or("");

                if fail_c.load(Ordering::SeqCst) {
                    let _ = stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }

                if first_line.contains("GET /resolve") {
                    let url = if first_line.contains("mid=wy_cross_m4a_002") {
                        format!("http://{audio_addr}/audio/m4a_container?token=m4a")
                    } else if first_line.contains("q=flac") {
                        format!("http://{audio_addr}/audio/flac_gate?token=abc")
                    } else {
                        format!("http://{audio_addr}/audio/chunked_stream?token=def")
                    };
                    let body = format!(r#"{{"url":"{url}"}}"#);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else if first_line.contains("GET /audio/m4a_container") {
                    let fake_m4a = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A mp42isom";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        fake_m4a.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(fake_m4a).await;
                } else if first_line.contains("GET /audio/flac_gate") {
                    // 第三方源域名不应收到硬编码的 https://y.qq.com Referer
                    assert!(
                        !req_str.to_ascii_lowercase().contains("referer: https://y.qq.com"),
                        "unexpected foreign QQ referer: {req_str}"
                    );
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 16\r\nConnection: close\r\n\r\nID3\x04\x00\x00\x00\x00\x00\x00000000")
                        .await;
                } else if first_line.contains("GET /audio/chunked_stream") {
                    assert!(
                        !req_str.to_ascii_lowercase().contains("referer: https://y.qq.com"),
                        "unexpected foreign QQ referer: {req_str}"
                    );
                    assert!(
                        req_str.contains("Mozilla/5.0"),
                        "expected browser User-Agent: {req_str}"
                    );
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                        .await;
                    for part in SILENT_MP3.chunks(2048) {
                        let hdr = format!("{:X}\r\n", part.len());
                        let _ = stream.write_all(hdr.as_bytes()).await;
                        let _ = stream.write_all(part).await;
                        let _ = stream.write_all(b"\r\n").await;
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                }
            });
        }
    });

    let upstream_addr = spawn_mock_trim_music().await;
    let upstream = Arc::new(UpstreamClient::new(Some(UpstreamEndpoint::Tcp(upstream_addr))));
    let runtime = AppRuntime::start(data_dir, upstream).unwrap();

    // 注入离线网易云搜索结果（模拟《我的一个道姑朋友》51.5 MB FLAC + 11 MB 320k MP3；id=0 使官方歌词快速走离线自定义音源兜底）
    struct NeteaseCustomTrackStub;
    impl OnlineSearchBackend for NeteaseCustomTrackStub {
        fn search_page(
            &self,
            _platform: String,
            _separator: String,
            _keyword: String,
            _page: u32,
            _limit: u32,
            _netease_cookie: String,
        ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>> {
            Box::pin(async move {
                Ok(RawPlatformSearchPage {
                    songs: vec![
                        json!({
                            "mid": "wy_synthetic_1367452194",
                            "id": 0,
                            "title": "我的一个道姑朋友",
                            "artist": "双笙",
                            "album": "我的一个道姑朋友",
                            "duration": 284,
                            "qualities": [
                                { "quality": "flac", "filename": "wy_synthetic_1367452194_lossless.flac", "size": 53_966_376u64 },
                                { "quality": "320kmp3", "filename": "wy_synthetic_1367452194_exhigh.mp3", "size": 11_366_444u64 }
                            ]
                        }),
                        json!({
                            "mid": "wy_cross_m4a_002",
                            "id": 0,
                            "title": "跨格式容器测试曲",
                            "artist": "双笙",
                            "album": "测试集",
                            "duration": 200,
                            "qualities": [
                                { "quality": "320kmp3", "filename": "wy_cross_m4a_002_exhigh.mp3", "size": 8_000_000u64 }
                            ]
                        }),
                    ],
                    has_more: false,
                    total: Some(2),
                })
            })
        }
    }
    runtime.set_search_backend(Arc::new(NeteaseCustomTrackStub));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap().to_string();
    let rt_p = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = proxy_listener.accept().await else { break };
            let rt_c = rt_p.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_proxy_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap().to_string();
    let rt_a = runtime.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = admin_listener.accept().await else { break };
            let rt_c = rt_a.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), service_fn(move |r| handle_admin_request(r, rt_c.clone())))
                    .await;
            });
        }
    });

    // 导入支持 wy (musicUrl + lyric) 的洛雪自定义音源，并启用 netease 搜索与保存目录
    let lx_script = format!(
        r#"/**
 * @name 网易云自定义适配测试源
 * @version 1.0.0
 */
const {{ EVENT_NAMES, request, on, send }} = globalThis.lx;
on(EVENT_NAMES.request, ({{ source, action, info }}) => {{
  if (action === "lyric") {{
    return Promise.resolve({{ lyric: "[00:00.00]而你撑伞拥我入怀中\n", tlyric: "" }});
  }}
  return new Promise((resolve, reject) => {{
    request("http://{audio_addr}/resolve?src=" + source + "&mid=" + info.musicInfo.songmid + "&q=" + info.type, {{ timeout: 4000 }}, (err, resp) => {{
      if (err) return reject(err);
      if (resp.statusCode !== 200 || !resp.body || !resp.body.url) return reject(new Error("upstream 503"));
      resolve(resp.body.url);
    }});
  }});
}});
send(EVENT_NAMES.inited, {{
  status: true,
  sources: {{
    wy: {{ name: "网易云", type: "music", actions: ["musicUrl", "lyric"], qualitys: ["128k", "320k", "flac"] }}
  }}
}});
"#
    );

    let (st_imp, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/custom-sources/import-lx",
        Some(json!({ "script": lx_script })),
        None,
    )
    .await;
    assert_eq!(st_imp, StatusCode::OK);

    let mut cfg = runtime.env.get();
    cfg.save_dir = save_dir.to_string_lossy().to_string();
    cfg.enabled_platforms = vec!["netease".to_string()];
    cfg.clear_after_download = true;
    let (st_cfg, _) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/settings",
        Some(serde_json::to_value(&cfg).unwrap()),
        None,
    )
    .await;
    assert_eq!(st_cfg, StatusCode::OK);

    // 搜索并将歌曲注册到 TrackRegistry
    let (_, srch) = send_http(
        &admin_addr,
        Method::POST,
        "/app/hotmusic-fnos/api/test/search",
        Some(json!({ "keyword": "我的一个道姑朋友", "page": 1, "pageSize": 10 })),
        None,
    )
    .await;
    let track_guid = srch["tracks"][0]["guid"].as_str().unwrap().to_string();
    let cross_m4a_guid = srch["tracks"][1]["guid"].as_str().unwrap().to_string();

    // 阶段 1：上游 503 故障时投递至「⬇ 下载无损到曲库」，任务应进入 Error 状态
    let (st_add1, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({
            "playlistGUID": DOWNLOAD_PLAYLIST_GUID,
            "trackGUIDs": [track_guid]
        })),
        None,
    )
    .await;
    assert_eq!(st_add1, StatusCode::OK);

    let deadline1 = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut saw_error = false;
    while std::time::Instant::now() < deadline1 {
        let (_, tasks_res) = send_http(&admin_addr, Method::GET, "/app/hotmusic-fnos/api/tasks", None, None).await;
        if let Some(arr) = tasks_res["tasks"].as_array() {
            if arr.iter().any(|t| t["status"].as_str() == Some("error")) {
                saw_error = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(saw_error, "首次上游 503 应记录为 error 任务");

    // 阶段 2：恢复音源服务后，用户在飞牛音乐再次将同一首歌投递到「⬇ 下载无损到曲库」：
    // - 应自动清理旧 Error 记录并重新发起下载（不再被旧失败记录锁死）；
    // - flac 伪无损流（Content-Type: audio/mpeg）自动降级到 320kmp3 且不残留 0 字节 .flac；
    // - 320kmp3 无 Content-Length 的 chunked 流正常完成，并通过自定义源 lyric 兜底写入标签；
    // - 下载完成后自动移出「⬇ 下载无损到曲库」虚拟歌单。
    should_fail.store(false, Ordering::SeqCst);

    let (st_add2, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({
            "playlistGUID": DOWNLOAD_PLAYLIST_GUID,
            "trackGUIDs": [track_guid]
        })),
        None,
    )
    .await;
    assert_eq!(st_add2, StatusCode::OK);

    let expected_mp3 = save_dir.join("我的一个道姑朋友 - 双笙.mp3");
    let unexpected_flac = save_dir.join("我的一个道姑朋友 - 双笙.flac");
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut finished = false;
    while std::time::Instant::now() < deadline2 {
        if let Some(reg_entry) = runtime.registry.get(&track_guid) {
            if reg_entry.saved_path.is_some() && expected_mp3.is_file() {
                finished = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(finished, "再次投递后应自动重试并完成降级落盘");
    assert!(!unexpected_flac.exists(), "伪无损降级后不应残留 0 字节 .flac 占位文件");
    assert!(std::fs::metadata(&expected_mp3).unwrap().len() >= SILENT_MP3.len() as u64);

    // 校验飞牛「⬇ 下载无损到曲库」歌单已同步自动清空该曲目
    let (_, dl_pl) = send_http(
        &proxy_addr,
        Method::GET,
        &format!("/music/api/v1/track/playlist-detail/list?playlistGUID={DOWNLOAD_PLAYLIST_GUID}&page=1&size=-1"),
        None,
        None,
    )
    .await;
    assert_eq!(dl_pl["data"]["total"], 0);

    // 阶段 3：验证 320kmp3 请求实际返回 ftypM4A 容器魔数时，落盘文件自动从 .mp3 修正为 .m4a
    let mut cfg_no_meta = runtime.env.get();
    cfg_no_meta.write_metadata = false;
    let _ = runtime.update_settings(cfg_no_meta).unwrap();

    let (st_add3, _) = send_http(
        &proxy_addr,
        Method::POST,
        "/music/api/v1/playlist/add-track",
        Some(json!({
            "playlistGUID": DOWNLOAD_PLAYLIST_GUID,
            "trackGUIDs": [cross_m4a_guid]
        })),
        None,
    )
    .await;
    assert_eq!(st_add3, StatusCode::OK);

    let expected_m4a = save_dir.join("跨格式容器测试曲 - 双笙.m4a");
    let unexpected_mp3 = save_dir.join("跨格式容器测试曲 - 双笙.mp3");
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut m4a_done = false;
    while std::time::Instant::now() < deadline3 {
        if expected_m4a.is_file() {
            m4a_done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(m4a_done, "跨格式 M4A 容器魔数应自动修正落盘后缀为 .m4a");
    assert!(!unexpected_mp3.exists(), "修正后缀后不应残留错误后缀的 .mp3 文件");

    let _ = std::fs::remove_dir_all(tmp_root);
}
