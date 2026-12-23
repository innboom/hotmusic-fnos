//! 网易云音乐「每日推荐」获取模块。
//!
//! - 已登录（Cookie 含 `MUSIC_U`）：调用 `/api/v3/discovery/recommend/songs` 获取账号个性化每日推荐歌曲，
//!   并通过 `song::fetch_details` 补全完整音质（超清母带 / Hi-Res / FLAC 等）。
//! - 未登录或登录态过期时：平滑回退至网易云官方热歌/飙升推荐歌单，确保歌单立即可播。

use serde_json::{json, Value};

use super::{
    client::{api, cookie_value},
    playlist::fetch_playlist_songs_page,
    song,
};

pub async fn fetch_daily_recommend(separator: &str, cookie: &str) -> Result<Value, String> {
    let has_login = !cookie_value(cookie, "MUSIC_U").is_empty();

    if has_login {
        // 优先 v3 个性化日推接口，兼容 v1
        let raw_res = match api("/api/v3/discovery/recommend/songs", json!({}), cookie).await {
            Ok(v) => Ok(v),
            Err(_) => api("/api/v1/discovery/recommend/songs", json!({}), cookie).await,
        };

        if let Ok(data) = raw_res {
            let arr = data["data"]["dailySongs"]
                .as_array()
                .or_else(|| data["recommend"].as_array());
            if let Some(rows) = arr {
                let ids: Vec<u64> = rows
                    .iter()
                    .filter_map(|v| v["id"].as_u64())
                    .take(40)
                    .collect();
                if !ids.is_empty() {
                    if let Ok(songs) = song::fetch_details(&ids, separator, cookie).await {
                        if !songs.is_empty() {
                            return Ok(json!({
                                "platform": "netease",
                                "personalized": true,
                                "sourceLabel": "网易云音乐 · 私人每日推荐",
                                "songs": songs,
                            }));
                        }
                    }
                }
            }
        }
    }

    // 未登录或接口未返回个性化歌曲时，回退到网易云飙升榜 / 热歌榜前 30 首
    for fallback_id in ["19723756", "3778678"] {
        if let Ok(raw) =
            fetch_playlist_songs_page(separator, fallback_id.to_string(), cookie, Some(1)).await
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(arr) = parsed["songs"].as_array() {
                    let songs: Vec<Value> = arr.iter().take(30).cloned().collect();
                    if !songs.is_empty() {
                        let tip = if has_login {
                            "网易云音乐 · 精选日推（个性化接口未返回，已回退热推）"
                        } else {
                            "网易云音乐 · 热门日推（扫码登录后解锁私人每日推荐）"
                        };
                        return Ok(json!({
                            "platform": "netease",
                            "personalized": false,
                            "sourceLabel": tip,
                            "songs": songs,
                        }));
                    }
                }
            }
        }
    }

    Err("获取网易云每日推荐失败，请检查网络连接或重新扫码登录".into())
}
