//! 飞牛音乐「每日推荐」与虚拟动作歌单（「⬇ 下载无损到曲库」+ 用户本地歌单在线曲目附加表）管理器。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::registry::{build_fnmusic_track_vo, now_secs, OnlineTrackEntry};

/// 固定 32 位合法小写 hex 伪装歌单 GUID（以 `f07e` 开头，区别于单曲 `f07d` 与飞牛原生本地歌单）。
pub const DAILY_PLAYLIST_GUID: &str = "f07ed111000000000000000000000001";
pub const DOWNLOAD_PLAYLIST_GUID: &str = "f07ed000000000000000000000000002";

pub fn is_virtual_playlist_guid(guid: &str) -> bool {
    let trimmed = guid.trim();
    trimmed == DAILY_PLAYLIST_GUID || trimmed == DOWNLOAD_PLAYLIST_GUID
}

/// 无第三方时间库下按东八区 (UTC+8) 计算当日 `YYYY-MM-DD` 与 `MM-DD`。
pub fn today_date_cn() -> (String, String) {
    let secs = now_secs() + 8 * 3600;
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (format!("{y:04}-{m:02}-{d:02}"), format!("{m:02}-{d:02}"))
}

pub fn platform_cn_name(platform: &str) -> &'static str {
    match platform {
        "netease" => "网易云",
        "qqmusic" => "QQ音乐",
        "kugou" => "酷狗",
        "kuwo" => "酷我",
        "migu" => "咪咕",
        _ => "精选",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyRecommendBundle {
    pub day: String,
    pub requested_platform: String,
    pub resolved_platform: String,
    pub personalized: bool,
    pub source_label: String,
    pub updated_at: u64,
    pub tracks: Vec<OnlineTrackEntry>,
}

/// 构造对齐飞牛音乐 `/music/api/v1/playlist/list` 与 `/playlist/detail` 契约的歌单对象。
pub fn build_fnmusic_playlist_record(
    guid: &str,
    name: &str,
    description: &str,
    cover_id: &str,
    track_count: usize,
    updated_at: u64,
) -> Value {
    let ts = if updated_at > 0 { updated_at } else { now_secs() };
    let cid = if cover_id.is_empty() { guid } else { cover_id };
    json!({
        "guid": guid,
        "id": guid,
        "name": name,
        "title": name,
        "description": description,
        "desc": description,
        "coverId": cid,
        "coverUrl": format!("/music/api/v1/static/cover?coverId={cid}"),
        "trackCount": track_count,
        "createdAt": ts,
        "updatedAt": ts,
    })
}

/// 为注入歌单曲目补齐飞牛音乐歌单详情页所需的时间戳与关联对象字段。
pub fn build_fnmusic_playlist_track_vo(entry: &OnlineTrackEntry, show_source_prefix: bool) -> Value {
    let mut vo = build_fnmusic_track_vo(entry, show_source_prefix);
    let ts = if entry.updated_at > 0 {
        entry.updated_at
    } else {
        now_secs()
    };
    if let Some(obj) = vo.as_object_mut() {
        obj.insert("createdAt".into(), json!(ts));
        obj.insert("updatedAt".into(), json!(ts));
        obj.insert("year".into(), Value::Null);
        obj.insert("discNo".into(), Value::Null);
        obj.insert("trackNo".into(), Value::Null);
        obj.insert("isrc".into(), json!(""));
        if let Some(artists) = obj.get_mut("artists").and_then(Value::as_array_mut) {
            for a in artists {
                if let Some(ao) = a.as_object_mut() {
                    let ag = ao
                        .get("guid")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if ao.get("coverId").is_none_or(Value::is_null) && !ag.is_empty() {
                        ao.insert("coverId".into(), json!(ag));
                    }
                    ao.insert("createdAt".into(), json!(ts));
                    ao.insert("updatedAt".into(), json!(ts));
                }
            }
        }
        if let Some(alb) = obj.get_mut("album").and_then(Value::as_object_mut) {
            alb.insert("createdAt".into(), json!(ts));
            alb.insert("updatedAt".into(), json!(ts));
            alb.insert("releaseDate".into(), json!(""));
            alb.insert("barcode".into(), json!(""));
        }
    }
    vo
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistExtrasSnapshot {
    /// `playlist_guid` -> 按添加顺序排列的在线曲目 `guid` 列表（含 `DOWNLOAD_PLAYLIST_GUID` 及用户自建歌单如 `car`）
    #[serde(default)]
    playlist_tracks: HashMap<String, Vec<String>>,
    /// 用户从今日每日推荐中手动移除的曲目 `guid` 集合（按 `day` 隔离）
    #[serde(default)]
    daily_removed_day: String,
    #[serde(default)]
    daily_removed_guids: HashSet<String>,
}

/// 持久化管理：
/// 1. 每日推荐缓存 (`daily-recommend-cache.json`)
/// 2. 歌单在线曲目附加表 (`playlist-extras.json`，同时服务「⬇ 下载无损到曲库」与用户自建歌单添加在线歌曲)
pub struct PlaylistAndRecommendStore {
    daily_cache: RwLock<Option<DailyRecommendBundle>>,
    daily_cache_path: PathBuf,
    extras: RwLock<PlaylistExtrasSnapshot>,
    extras_path: PathBuf,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl PlaylistAndRecommendStore {
    pub fn load(data_dir: &Path) -> Self {
        let daily_cache_path = data_dir.join("daily-recommend-cache.json");
        let daily_cache = std::fs::read_to_string(&daily_cache_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<DailyRecommendBundle>(&raw).ok());

        let extras_path = data_dir.join("playlist-extras.json");
        let extras = std::fs::read_to_string(&extras_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PlaylistExtrasSnapshot>(&raw).ok())
            .unwrap_or_default();

        Self {
            daily_cache: RwLock::new(daily_cache),
            daily_cache_path,
            extras: RwLock::new(extras),
            extras_path,
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn refresh_guard(&self) -> &tokio::sync::Mutex<()> {
        &self.refresh_lock
    }

    pub fn get_cached_daily(&self) -> Option<DailyRecommendBundle> {
        self.daily_cache.read().unwrap().clone()
    }

    pub fn set_cached_daily(&self, bundle: DailyRecommendBundle) {
        if let Ok(bytes) = serde_json::to_vec_pretty(&bundle) {
            let _ = atomic_write(&self.daily_cache_path, &bytes);
        }
        *self.daily_cache.write().unwrap() = Some(bundle);
    }

    pub fn clear_cached_daily(&self) {
        *self.daily_cache.write().unwrap() = None;
        let _ = std::fs::remove_file(&self.daily_cache_path);
    }

    /// 过滤今日被用户从「每日推荐」中手动移除的曲目。
    pub fn filter_daily_tracks(&self, day: &str, tracks: &[OnlineTrackEntry]) -> Vec<OnlineTrackEntry> {
        let guard = self.extras.read().unwrap();
        if guard.daily_removed_day != day || guard.daily_removed_guids.is_empty() {
            return tracks.to_vec();
        }
        tracks
            .iter()
            .filter(|t| !guard.daily_removed_guids.contains(&t.guid))
            .cloned()
            .collect()
    }

    pub fn remove_from_daily(&self, day: &str, guids: &[String]) -> usize {
        let mut guard = self.extras.write().unwrap();
        if guard.daily_removed_day != day {
            guard.daily_removed_day = day.to_string();
            guard.daily_removed_guids.clear();
        }
        let mut count = 0;
        for g in guids {
            if guard.daily_removed_guids.insert(g.clone()) {
                count += 1;
            }
        }
        let snap = guard.clone();
        drop(guard);
        self.persist_extras(&snap);
        count
    }

    /// 将在线歌曲追加至指定歌单（支持 `DOWNLOAD_PLAYLIST_GUID` 及任意飞牛官方歌单如 `car`），去重返回新增数量。
    pub fn add_tracks_to_playlist(&self, playlist_guid: &str, track_guids: &[String]) -> usize {
        if playlist_guid.is_empty() || track_guids.is_empty() {
            return 0;
        }
        let mut guard = self.extras.write().unwrap();
        let list = guard
            .playlist_tracks
            .entry(playlist_guid.to_string())
            .or_default();
        let mut added = 0;
        for g in track_guids {
            if !g.is_empty() && !list.contains(g) {
                // 下载歌单最新投递排在最前，普通歌单追加在末尾
                if playlist_guid == DOWNLOAD_PLAYLIST_GUID {
                    list.insert(0, g.clone());
                } else {
                    list.push(g.clone());
                }
                added += 1;
            }
        }
        let snap = guard.clone();
        drop(guard);
        if added > 0 {
            self.persist_extras(&snap);
        }
        added
    }

    pub fn remove_tracks_from_playlist(&self, playlist_guid: &str, track_guids: &[String]) -> usize {
        if playlist_guid.is_empty() || track_guids.is_empty() {
            return 0;
        }
        let want: HashSet<&str> = track_guids.iter().map(String::as_str).collect();
        let mut guard = self.extras.write().unwrap();
        let mut removed = 0;
        if let Some(list) = guard.playlist_tracks.get_mut(playlist_guid) {
            let before = list.len();
            list.retain(|g| !want.contains(g.as_str()));
            removed = before.saturating_sub(list.len());
            if list.is_empty() {
                guard.playlist_tracks.remove(playlist_guid);
            }
        }
        let snap = guard.clone();
        drop(guard);
        if removed > 0 {
            self.persist_extras(&snap);
        }
        removed
    }

    pub fn get_playlist_track_guids(&self, playlist_guid: &str) -> Vec<String> {
        self.extras
            .read()
            .unwrap()
            .playlist_tracks
            .get(playlist_guid)
            .cloned()
            .unwrap_or_default()
    }

    pub fn extra_track_count(&self, playlist_guid: &str) -> usize {
        self.extras
            .read()
            .unwrap()
            .playlist_tracks
            .get(playlist_guid)
            .map_or(0, Vec::len)
    }

    /// 清空飞牛「⬇ 下载无损到曲库」歌单记录（保留仍在下载中的曲目 GUID），返回实际清除的飞牛记录条数。
    pub fn clear_download_playlist_except(&self, keep_guids: &HashSet<String>) -> usize {
        let mut guard = self.extras.write().unwrap();
        let mut removed = 0;
        if let Some(list) = guard.playlist_tracks.get_mut(DOWNLOAD_PLAYLIST_GUID) {
            let before = list.len();
            list.retain(|g| keep_guids.contains(g));
            removed = before.saturating_sub(list.len());
            if list.is_empty() {
                guard.playlist_tracks.remove(DOWNLOAD_PLAYLIST_GUID);
            }
        }
        let snap = guard.clone();
        drop(guard);
        if removed > 0 {
            self.persist_extras(&snap);
        }
        removed
    }

    fn persist_extras(&self, snap: &PlaylistExtrasSnapshot) {
        if let Ok(bytes) = serde_json::to_vec_pretty(snap) {
            let _ = atomic_write(&self.extras_path, &bytes);
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(windows)]
    if path.exists() {
        std::fs::copy(&tmp, path)?;
        let _ = std::fs::remove_file(&tmp);
        return Ok(());
    }
    std::fs::rename(&tmp, path)
}
