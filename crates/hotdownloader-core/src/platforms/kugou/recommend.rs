//! 酷狗音乐「每日推荐」获取模块。
//!
//! - 已登录（保存有 `userid` 与 `token`）：调用 `gateway.kugou.com/everyday_song_recommend`
//!   (`x-router: everydayrec.service.kugou.com`) 获取账号每日推荐单曲。
//! - 未登录或结果为空时：平滑回退至游客日推或热门每日推荐歌单。

use serde_json::{json, Value};

use super::{
    client::{request, text, validate_id},
    login::Store,
    parser::parse_song,
    playlist::{fetch_playlist_songs_page, search_playlists},
};

/// 归一化酷狗日推返回的条目：部分接口返回有有效 hash 但未填 `filesize`（为 0），
/// 补充预估字节数以通过 `parser::parse_song` 的品质非零校验。
fn normalize_kugou_recommend_item(item: &Value) -> Value {
    let mut cloned = item.clone();
    if let Some(obj) = cloned.as_object_mut() {
        let has_any_size = [
            "FileSize",
            "size",
            "HQFileSize",
            "SQFileSize",
            "ResFileSize",
        ]
        .iter()
        .any(|k| obj.get(*k).and_then(Value::as_u64).unwrap_or(0) > 0)
            || obj
                .get("audio_info")
                .and_then(|ai| {
                    ["filesize", "filesize_128", "filesize_320", "filesize_flac", "filesize_high"]
                        .iter()
                        .find_map(|k| ai.get(*k).and_then(Value::as_u64).filter(|n| *n > 0))
                })
                .is_some();

        if !has_any_size {
            if let Some(fs) = obj.get("file_size").and_then(Value::as_u64).filter(|n| *n > 0) {
                obj.insert("FileSize".into(), json!(fs));
            } else {
                // 若存在 hash_flac / hash_320 / hash 但服务端省略了 filesize，按常规大小兜底以便构建品质项
                if let Some(ai) = obj.get_mut("audio_info").and_then(Value::as_object_mut) {
                    if ai.get("hash_high").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                        ai.insert("filesize_high".into(), json!(52_000_000_u64));
                    }
                    if ai.get("hash_flac").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                        ai.insert("filesize_flac".into(), json!(28_000_000_u64));
                    }
                    if ai.get("hash_320").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                        ai.insert("filesize_320".into(), json!(9_600_000_u64));
                    }
                    if ai.get("hash").and_then(Value::as_str).is_some_and(|h| h.len() == 32)
                        || ai.get("hash_128").and_then(Value::as_str).is_some_and(|h| h.len() == 32)
                    {
                        ai.insert("filesize".into(), json!(3_800_000_u64));
                    }
                }
                if obj.get("SQFileHash").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                    obj.insert("SQFileSize".into(), json!(28_000_000_u64));
                } else if obj.get("hash_flac").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                    let h = obj["hash_flac"].clone();
                    obj.insert("SQFileHash".into(), h);
                    obj.insert("SQFileSize".into(), json!(28_000_000_u64));
                }
                if obj.get("HQFileHash").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                    obj.insert("HQFileSize".into(), json!(9_600_000_u64));
                } else if obj.get("hash_320").and_then(Value::as_str).is_some_and(|h| h.len() == 32) {
                    let h = obj["hash_320"].clone();
                    obj.insert("HQFileHash".into(), h);
                    obj.insert("HQFileSize".into(), json!(9_600_000_u64));
                }
                if obj.get("hash").and_then(Value::as_str).is_some_and(|h| h.len() == 32)
                    || obj.get("FileHash").and_then(Value::as_str).is_some_and(|h| h.len() == 32)
                {
                    obj.insert("FileSize".into(), json!(3_800_000_u64));
                }
            }
        }
    }
    cloned
}

fn extract_kugou_recommend_songs(resp: &Value, separator: &str) -> Vec<Value> {
    let rows = resp["data"]["song_list"]
        .as_array()
        .or_else(|| resp["data"]["songs"].as_array())
        .or_else(|| resp["data"]["list"].as_array())
        .or_else(|| resp["data"]["info"].as_array());
    let Some(list) = rows else {
        return Vec::new();
    };
    list.iter()
        .map(normalize_kugou_recommend_item)
        .filter_map(|item| parse_song(&item, separator))
        .take(35)
        .collect()
}

pub async fn fetch_daily_recommend(store: &Store, separator: &str) -> Result<Value, String> {
    let auth_params = store.request_params().ok().filter(|p| {
        validate_id(&text(&p["userid"])).is_ok() && !text(&p["token"]).is_empty()
    });
    let has_login = auth_params.is_some();

    // 1. 已登录：请求酷狗官方账号每日推荐
    if let Some(mut params) = auth_params {
        let uid = text(&params["userid"]);
        if let Some(obj) = params.as_object_mut() {
            obj.insert("platform".into(), json!("android"));
        }
        if let Ok(resp) = request(
            "/everyday_song_recommend",
            "everydayrec.service.kugou.com",
            params,
            Some(json!({
                "platform": "android",
                "userid": uid,
            })),
        )
        .await
        {
            let songs = extract_kugou_recommend_songs(&resp, separator);
            if !songs.is_empty() {
                return Ok(json!({
                    "platform": "kugou",
                    "personalized": true,
                    "sourceLabel": "酷狗音乐 · 私人每日推荐",
                    "songs": songs,
                }));
            }
        }
    }

    // 2. 未登录或个性化返回为空：尝试游客日推接口
    if let Ok(resp) = request(
        "/everyday_song_recommend",
        "everydayrec.service.kugou.com",
        json!({ "platform": "android" }),
        Some(json!({ "platform": "android", "userid": "0" })),
    )
    .await
    {
        let songs = extract_kugou_recommend_songs(&resp, separator);
        if !songs.is_empty() {
            let tip = if has_login {
                "酷狗音乐 · 精选每日推荐"
            } else {
                "酷狗音乐 · 热门日推（扫码登录后解锁私人每日推荐）"
            };
            return Ok(json!({
                "platform": "kugou",
                "personalized": has_login,
                "sourceLabel": tip,
                "songs": songs,
            }));
        }
    }

    // 3. 兜底：通过酷狗热门日推歌单获取
    if let Ok(pl_raw) = search_playlists("每日推荐".into(), 1, 5).await {
        if let Ok(pl_val) = serde_json::from_str::<Value>(&pl_raw) {
            if let Some(arr) = pl_val["playlists"].as_array() {
                for pl in arr {
                    let pid = pl["id"].as_str().unwrap_or("");
                    if pid.is_empty() {
                        continue;
                    }
                    if let Ok(songs_raw) =
                        fetch_playlist_songs_page(separator, pid.to_string(), Some(1)).await
                    {
                        if let Ok(songs_val) = serde_json::from_str::<Value>(&songs_raw) {
                            if let Some(s_arr) = songs_val["songs"].as_array() {
                                let songs: Vec<Value> = s_arr.iter().take(30).cloned().collect();
                                if !songs.is_empty() {
                                    return Ok(json!({
                                        "platform": "kugou",
                                        "personalized": false,
                                        "sourceLabel": "酷狗音乐 · 热门日推（扫码登录后解锁私人每日推荐）",
                                        "songs": songs,
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Err("获取酷狗每日推荐失败，请检查网络连接或重新扫码登录".into())
}
