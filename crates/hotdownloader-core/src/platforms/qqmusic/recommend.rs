//! QQ 音乐「每日推荐」获取模块。
//!
//! - 已登录（保存有 `loginUin` 与 `authst`）：
//!   1. 请求 `music.recommend.RecommendFeed` (`get_recommend_feed`) 提取账号专属「每日 30 首」歌单卡片并通过 `CgiGetDiss` 拉取；
//!   2. 若卡片结构调整或曲目不足，自动结合 `music.recommend.TrackRelationServer` (`GetRadarSong`) 与
//!      `music.radioProxy.MbTrackRadioSvr` (`get_radio_track`) 个性化推荐补齐至 30 首；
//!   3. 所有曲目均走 `parser::parse_song` 构建完整臻品母带 / Hi-Res / FLAC 品质。
//! - 未登录时：平滑回退至 `newsong.NewSongServer` (`get_new_song_info`) 最新推荐单曲。

use std::collections::HashSet;

use serde_json::{json, Value};

use super::login::LoginCredentialStore;
use super::parser::parse_song;
use crate::platforms::CLIENT;

fn read_login_auth(store: &dyn LoginCredentialStore) -> Option<(String, String)> {
    let settings = store.load().ok()?;
    let uin = settings["loginUin"].as_str().unwrap_or("").trim();
    let authst = settings["authst"].as_str().unwrap_or("").trim();
    if uin.is_empty() || authst.is_empty() || !uin.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((uin.to_string(), authst.to_string()))
}

async fn call_musicu(
    module: &str,
    method: &str,
    param: Value,
    uin_auth: Option<(&str, &str)>,
) -> Result<Value, String> {
    let key = format!("{module}.{method}");
    let comm = match uin_auth {
        Some((uin, authst)) => json!({
            "ct": "11",
            "cv": "13020508",
            "v": "13020508",
            "tmeAppID": "qqmusic",
            "format": "json",
            "inCharset": "utf-8",
            "outCharset": "utf-8",
            "uin": uin,
            "authst": authst,
            "tmeLoginType": "6"
        }),
        None => json!({
            "ct": 24,
            "cv": 0,
            "format": "json",
            "inCharset": "utf-8",
            "outCharset": "utf-8",
            "uin": "0"
        }),
    };

    let payload = json!({
        "comm": comm,
        key.clone(): {
            "module": module,
            "method": method,
            "param": param,
        }
    });

    let resp = CLIENT
        .post("https://u.y.qq.com/cgi-bin/musicu.fcg")
        .header("Referer", "https://y.qq.com/")
        .header("Origin", "https://y.qq.com")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("QQ 音乐请求失败: {e}"))?
        .error_for_status()
        .map_err(|e| format!("QQ 音乐 HTTP 错误: {e}"))?;

    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 QQ 音乐响应失败: {e}"))?;
    let node = body.get(&key).ok_or("QQ 音乐响应缺少模块节点")?;
    if node["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(format!("QQ 音乐接口返回错误码: {}", node["code"]));
    }
    Ok(node.get("data").cloned().unwrap_or(Value::Null))
}

fn find_daily_disstid_in_feed(feed_data: &Value) -> Option<u64> {
    let shelves = feed_data["v_shelf"].as_array()?;
    for shelf in shelves {
        let Some(niches) = shelf["v_niche"].as_array() else {
            continue;
        };
        for niche in niches {
            let niche_title = niche["title_content"]
                .as_str()
                .or_else(|| niche["title_template"].as_str())
                .unwrap_or("");
            let Some(cards) = niche["v_card"].as_array() else {
                continue;
            };
            for card in cards {
                let title = card["title"]
                    .as_str()
                    .or_else(|| card["subtitle"].as_str())
                    .unwrap_or("");
                let combined = format!("{niche_title} {title}");
                let is_daily_card = combined.contains("每日")
                    || combined.contains("30首")
                    || combined.contains("日推")
                    || card["subtype"].as_u64() == Some(510);
                if is_daily_card {
                    for id_key in ["id", "tid", "sub_id", "disstid"] {
                        if let Some(n) = card[id_key]
                            .as_u64()
                            .or_else(|| card[id_key].as_str().and_then(|s| s.parse::<u64>().ok()))
                        {
                            if n > 10_000 {
                                return Some(n);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn push_unique_songs(
    out: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    raw_tracks: &[Value],
    separator: &str,
    max_count: usize,
) {
    for raw in raw_tracks {
        if out.len() >= max_count {
            break;
        }
        let target = raw.get("Track").unwrap_or(raw);
        if let Some(parsed) = parse_song(target, separator) {
            let mid = parsed["mid"].as_str().unwrap_or("").to_string();
            if !mid.is_empty() && seen.insert(mid) {
                out.push(parsed);
            }
        }
    }
}

pub async fn fetch_daily_recommend(
    store: &dyn LoginCredentialStore,
    separator: &str,
) -> Result<Value, String> {
    let auth = read_login_auth(store);
    let mut songs: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some((ref uin, ref authst)) = auth {
        // 1. 尝试首页 Feed 中的「每日 30 首」专属歌单卡片
        if let Ok(feed) = call_musicu(
            "music.recommend.RecommendFeed",
            "get_recommend_feed",
            json!({
                "direction": 0,
                "page": 1,
                "s_num": 0,
                "v_cache": []
            }),
            Some((uin, authst)),
        )
        .await
        {
            if let Some(disstid) = find_daily_disstid_in_feed(&feed) {
                if let Ok(diss) = call_musicu(
                    "music.srfDissInfo.DissInfo",
                    "CgiGetDiss",
                    json!({
                        "disstid": disstid,
                        "dirid": 0,
                        "tag": true,
                        "song_begin": 0,
                        "song_num": 40,
                        "userinfo": true,
                        "orderlist": true,
                        "onlysonglist": false
                    }),
                    Some((uin, authst)),
                )
                .await
                {
                    if let Some(arr) = diss["songlist"].as_array() {
                        push_unique_songs(&mut songs, &mut seen, arr, separator, 35);
                    }
                }
            }
        }

        // 2. 若专属卡片未命中或不足 20 首，使用私人雷达推荐与猜你喜欢补齐
        if songs.len() < 20 {
            if let Ok(radar) = call_musicu(
                "music.recommend.TrackRelationServer",
                "GetRadarSong",
                json!({
                    "Page": 1,
                    "ReqType": 0,
                    "FavSongs": [],
                    "EntranceSongs": []
                }),
                Some((uin, authst)),
            )
            .await
            {
                if let Some(arr) = radar["VecSongs"].as_array() {
                    push_unique_songs(&mut songs, &mut seen, arr, separator, 35);
                }
            }
        }

        if songs.len() < 20 {
            if let Ok(radio) = call_musicu(
                "music.radioProxy.MbTrackRadioSvr",
                "get_radio_track",
                json!({
                    "id": 99,
                    "num": 30,
                    "from": 0,
                    "scene": 0,
                    "song_ids": []
                }),
                Some((uin, authst)),
            )
            .await
            {
                if let Some(arr) = radio["tracks"].as_array() {
                    push_unique_songs(&mut songs, &mut seen, arr, separator, 35);
                }
            }
        }

        if !songs.is_empty() {
            return Ok(json!({
                "platform": "qqmusic",
                "personalized": true,
                "sourceLabel": "QQ 音乐 · 私人每日推荐",
                "songs": songs,
            }));
        }
    }

    // 未登录或私人接口未返回时，回退至 QQ 音乐官方新歌推荐
    if let Ok(newsong) = call_musicu(
        "newsong.NewSongServer",
        "get_new_song_info",
        json!({ "type": 5 }),
        None,
    )
    .await
    {
        if let Some(arr) = newsong["songlist"].as_array() {
            push_unique_songs(&mut songs, &mut seen, arr, separator, 30);
        }
    }

    if !songs.is_empty() {
        let tip = if auth.is_some() {
            "QQ 音乐 · 精选新歌日推（登录凭据可能已过期，重新扫码可恢复私人每日30首）"
        } else {
            "QQ 音乐 · 新歌热推（扫码登录后解锁私人每日推荐）"
        };
        return Ok(json!({
            "platform": "qqmusic",
            "personalized": false,
            "sourceLabel": tip,
            "songs": songs,
        }));
    }

    Err("获取 QQ 音乐每日推荐失败，请检查网络或重新扫码登录".into())
}
