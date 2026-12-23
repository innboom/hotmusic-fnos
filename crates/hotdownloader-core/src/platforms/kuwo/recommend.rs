//! 酷我音乐「每日推荐」获取模块（免登录直享臻品母带 / Hi-Res / FLAC）。
//!
//! 优先从酷我官方飙升榜 / 热歌榜 (`kbangserver.kuwo.cn/ksong.s`) 拉取今日推荐曲目（自带 `N_MINFO` / `MINFO` 无损音质信息），
//! 若榜单网关不可达则自动回退到酷我「每日推荐」精选歌单。

use reqwest::Url;
use serde_json::{json, Map, Value};

use super::{
    parser::parse_song,
    playlist::{fetch_playlist_songs_page, search_playlists},
};
use crate::platforms::CLIENT;

fn adapt_kuwo_bang_item(item: &Value) -> Value {
    let mut adapted = Map::new();
    if let Some(id_val) = item.get("id") {
        adapted.insert("id".to_string(), id_val.clone());
    }
    adapted.insert("SONGNAME".to_string(), item["name"].clone());
    adapted.insert("ARTIST".to_string(), item["artist"].clone());
    adapted.insert("ALBUM".to_string(), item["album"].clone());
    let duration = item["duration"]
        .as_u64()
        .or_else(|| item["duration"].as_str().and_then(|s| s.parse::<u64>().ok()))
        .unwrap_or(0);
    adapted.insert("DURATION".to_string(), Value::from(duration));
    adapted.insert("N_MINFO".to_string(), item["n_minfo"].clone());
    if adapted["N_MINFO"].is_null() {
        adapted.insert("N_MINFO".to_string(), item["N_MINFO"].clone());
    }
    adapted.insert("MINFO".to_string(), item["minfo"].clone());
    if adapted["MINFO"].is_null() {
        adapted.insert("MINFO".to_string(), item["MINFO"].clone());
    }
    if let Some(pic) = item.get("pic").or_else(|| item.get("albumpic")) {
        adapted.insert("albumpic".to_string(), pic.clone());
    }
    Value::Object(adapted)
}

async fn fetch_kuwo_bang(bang_id: &str, separator: &str) -> Result<Vec<Value>, String> {
    let url = Url::parse_with_params(
        "http://kbangserver.kuwo.cn/ksong.s",
        &[
            ("from", "pc"),
            ("fmt", "json"),
            ("pn", "0"),
            ("rn", "35"),
            ("type", "bang"),
            ("data", "content"),
            ("id", bang_id),
            ("show_copyright_off", "1"),
            ("pcmp4", "1"),
            ("isbang", "1"),
            ("vipver", "MUSIC_9.0.5.0_W1"),
        ],
    )
    .map_err(|e| e.to_string())?;

    let resp = CLIENT
        .get(url)
        .header("Referer", "http://www.kuwo.cn/")
        .header("User-Agent", "Mozilla/5.0")
        .send()
        .await
        .map_err(|e| format!("酷我榜单网络错误: {e}"))?;
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析酷我榜单失败: {e}"))?;
    let list = data["musiclist"]
        .as_array()
        .ok_or("酷我榜单缺少 musiclist")?;
    let songs: Vec<Value> = list
        .iter()
        .map(adapt_kuwo_bang_item)
        .filter_map(|v| parse_song(&v, separator))
        .take(35)
        .collect();
    Ok(songs)
}

pub async fn fetch_daily_recommend(separator: &str) -> Result<Value, String> {
    // 93: 酷我飙升榜，16: 酷我热歌榜
    for bang_id in ["93", "16"] {
        if let Ok(songs) = fetch_kuwo_bang(bang_id, separator).await {
            if !songs.is_empty() {
                return Ok(json!({
                    "platform": "kuwo",
                    "personalized": true,
                    "sourceLabel": "酷我音乐 · 免登录无损每日推荐",
                    "songs": songs,
                }));
            }
        }
    }

    // 兜底：通过酷我每日推荐精选歌单拉取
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
                                        "platform": "kuwo",
                                        "personalized": true,
                                        "sourceLabel": "酷我音乐 · 免登录精选日推",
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

    Err("获取酷我每日推荐失败，请检查网络连接".into())
}
