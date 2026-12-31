//! 在线曲目伪装 GUID 注册表与飞牛音乐 (`trim.music`) 协议响应构造器。
//!
//! 飞牛音乐 Web 与移动端 App 要求曲目 `guid` 为 32 位小写十六进制字符串（`coverId` 为 `track_<guid>`），
//! 且播放器无防护读取 `data.track.genres`（数组）、`album`（非空 name 对象）与 `artists`（非空数组）。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use hotdownloader_core::task::contract::{QualityItem, SongInput};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::ALL_QUALITIES;

/// 专属于 HotMusic 在线曲目的 32-hex GUID 魔数前缀（合法小写 hex `f07d`）。
pub const GUID_MAGIC_PREFIX: &str = "f07d";
const MAX_EPHEMERAL_ENTRIES: usize = 6000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistMeta {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnlineTrackEntry {
    pub guid: String,
    pub platform: String,
    pub song_id: u64,
    pub song_mid: String,
    pub media_mid: String,
    pub title: String,
    pub artist: String,
    pub artists: Vec<ArtistMeta>,
    pub album: String,
    pub duration_s: u64,
    pub cover_url: String,
    pub qualities: Vec<QualityItem>,
    pub top_quality: String,
    #[serde(default)]
    pub is_favorite: bool,
    #[serde(default)]
    pub saved_path: Option<String>,
    pub updated_at: u64,
}

impl OnlineTrackEntry {
    pub fn to_song_input(&self) -> SongInput {
        SongInput {
            platform: self.platform.clone(),
            id: self.song_id,
            mid: self.song_mid.clone(),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            cover_url: self.cover_url.clone(),
            media_mid: self.media_mid.clone(),
            qualities: self.qualities.clone(),
        }
    }

    pub fn platform_short_label(&self) -> &'static str {
        match self.platform.as_str() {
            "kuwo" => "酷我",
            "qqmusic" => "QQ",
            "netease" => "网易",
            "kugou" => "酷狗",
            "migu" => "咪咕",
            _ => "在线",
        }
    }
}

/// 生成确定性的 32 位小写 hex 伪装 GUID（以 `f07d` 开头 + 28 位 MD5 摘要）。
pub fn make_disguised_guid(platform: &str, song_mid: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("hotmusic-fnos:v1:{platform}:{song_mid}").as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    format!("{GUID_MAGIC_PREFIX}{}", &digest[4..32])
}

pub fn make_aux_guid(seed: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("hotmusic-aux:v1:{seed}").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// 从请求参数值（可能带 `track_` 前缀或 `:album` / `:lyric` 后缀）归一化出 32 位在线曲目 GUID。
pub fn normalize_online_guid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_prefix = trimmed.strip_prefix("track_").unwrap_or(trimmed);
    let base = without_prefix
        .split(':')
        .next()
        .unwrap_or(without_prefix)
        .trim();
    if base.len() == 32
        && base.starts_with(GUID_MAGIC_PREFIX)
        && base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Some(base.to_string())
    } else {
        None
    }
}

pub fn select_top_quality(qualities: &[QualityItem]) -> Option<&QualityItem> {
    for tier in ALL_QUALITIES {
        if let Some(q) = qualities.iter().find(|item| item.quality == *tier) {
            return Some(q);
        }
    }
    qualities.first()
}

fn format_from_quality_item(item: Option<&QualityItem>) -> (&'static str, u64) {
    let Some(q) = item else {
        return ("flac", 0);
    };
    let ext = Path::new(&q.filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let fmt = match ext.as_str() {
        "flac" | "mflac" | "ape" => "flac",
        "m4a" | "aac" => "m4a",
        "ogg" | "mgg" => "ogg",
        "mp3" => "mp3",
        _ => {
            if q.quality.contains("母带")
                || q.quality.contains("全景声")
                || q.quality.contains("环绕声")
                || q.quality == "hires"
                || q.quality == "flac"
            {
                "flac"
            } else {
                "mp3"
            }
        }
    };
    (fmt, q.size)
}

/// 将 `hotdownloader-core` 搜索出的单曲 JSON 解析为 `OnlineTrackEntry`。
pub fn entry_from_core_song(platform: &str, song: &Value) -> Option<OnlineTrackEntry> {
    let song_id = song["id"]
        .as_u64()
        .or_else(|| song["id"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let mut song_mid = song["mid"].as_str().unwrap_or("").trim().to_string();
    if song_mid.is_empty() && song_id > 0 {
        song_mid = song_id.to_string();
    }
    if song_mid.is_empty() {
        return None;
    }

    let title = song["title"].as_str().unwrap_or("").trim().to_string();
    if title.is_empty() {
        return None;
    }
    let artist = song["artist"]
        .as_str()
        .unwrap_or("未知歌手")
        .trim()
        .to_string();
    let artist = if artist.is_empty() {
        "未知歌手".to_string()
    } else {
        artist
    };
    let album = song["album"]
        .as_str()
        .unwrap_or("未知专辑")
        .trim()
        .to_string();
    let album = if album.is_empty() {
        "未知专辑".to_string()
    } else {
        album
    };
    let duration_s = song["duration"]
        .as_u64()
        .or_else(|| song["duration"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let cover_url = song["coverUrl"].as_str().unwrap_or("").trim().to_string();
    let media_mid = song["mediaMid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&song_mid)
        .to_string();

    let mut artists = Vec::new();
    if let Some(arr) = song["artists"].as_array() {
        for a in arr {
            let name = a["name"].as_str().unwrap_or("").trim();
            if !name.is_empty() {
                let id = a["id"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| a["id"].as_u64().map(|n| n.to_string()))
                    .unwrap_or_default();
                artists.push(ArtistMeta {
                    id,
                    name: name.to_string(),
                });
            }
        }
    }
    if artists.is_empty() {
        artists.push(ArtistMeta {
            id: String::new(),
            name: artist.clone(),
        });
    }

    let qualities: Vec<QualityItem> =
        serde_json::from_value::<Vec<QualityItem>>(song["qualities"].clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|q: &QualityItem| !q.quality.is_empty() && !q.filename.is_empty())
        .collect();
    if qualities.is_empty() {
        return None;
    }
    let top_quality = select_top_quality(&qualities)
        .map(|q| q.quality.clone())
        .unwrap_or_else(|| "flac".to_string());
    let guid = make_disguised_guid(platform, &song_mid);
    let now = now_secs();

    Some(OnlineTrackEntry {
        guid,
        platform: platform.to_string(),
        song_id,
        song_mid,
        media_mid,
        title,
        artist,
        artists,
        album,
        duration_s,
        cover_url,
        qualities,
        top_quality,
        is_favorite: false,
        saved_path: None,
        updated_at: now,
    })
}

/// 构造对齐飞牛音乐 Web / App 播放器解构契约的 Track VO。
pub fn build_fnmusic_track_vo(entry: &OnlineTrackEntry, show_source_prefix: bool) -> Value {
    let display_title = if show_source_prefix {
        format!(
            "[{}·{}] {}",
            entry.platform_short_label(),
            entry.top_quality,
            entry.title
        )
    } else {
        entry.title.clone()
    };

    let duration_ms = entry.duration_s.saturating_mul(1000);
    let top_q = entry
        .qualities
        .iter()
        .find(|q| q.quality == entry.top_quality)
        .or_else(|| select_top_quality(&entry.qualities));
    let (play_format, mut file_size) = format_from_quality_item(top_q);
    if let Some(saved) = entry.saved_path.as_deref() {
        if let Ok(meta) = std::fs::metadata(saved) {
            file_size = meta.len();
        }
    }

    // 虚拟路径不含斜杠，防止飞牛 1.1.19 文件夹视图误将其父路径识别为真实目录
    let spec_path = format!("{}.{}", entry.guid, play_format);
    let cover_id = format!("track_{}", entry.guid);
    let album_guid = make_aux_guid(&format!("{}:album", entry.guid));

    let artists_list: Vec<Value> = entry
        .artists
        .iter()
        .enumerate()
        .map(|(idx, a)| {
            json!({
                "guid": make_aux_guid(&format!("{}:artist:{idx}:{}", entry.guid, a.name)),
                "name": if a.name.is_empty() { "未知歌手" } else { &a.name },
                "coverId": Value::Null,
            })
        })
        .collect();

    let album_obj = json!({
        "name": if entry.album.is_empty() { "未知专辑" } else { &entry.album },
        "guid": album_guid,
        "artists": artists_list,
        "coverId": cover_id,
    });

    let audio_spec = json!({
        "path": spec_path,
        "format": play_format,
        "codec": play_format,
        "container": play_format,
        "duration": duration_ms,
        "size": file_size,
    });

    json!({
        "guid": entry.guid,
        "id": entry.guid,
        "title": display_title,
        "name": display_title,
        "artist": entry.artist,
        "artists": artists_list,
        "album": album_obj,
        "albumName": entry.album,
        "genres": [],
        "audioSpec": audio_spec,
        "duration": duration_ms,
        "duration_ms": duration_ms,
        "durationMs": duration_ms,
        "duration_s": entry.duration_s,
        "codec": play_format,
        "codecName": play_format,
        "format": play_format,
        "ext": play_format,
        "size": file_size,
        "file_size": file_size,
        "coverId": cover_id,
        "coverUrl": format!("/music/api/v1/static/cover?coverId={cover_id}"),
        "hasLyric": true,
        "isFavorite": entry.is_favorite,
        "isCue": false,
        "accessStatus": 0,
    })
}

/// 构造 `/music/api/v1/track/metadata` 与 `/music/api/v1/track/audio-info` 响应。
pub fn build_fnmusic_metadata_payload(entry: &OnlineTrackEntry) -> Value {
    let vo = build_fnmusic_track_vo(entry, false);
    let track = json!({
        "guid": entry.guid,
        "id": entry.guid,
        "title": entry.title,
        "artists": vo["artists"],
        "album": vo["album"],
        "genres": [],
        "duration": vo["duration"],
        "coverId": vo["coverId"],
        "coverUrl": vo["coverUrl"],
        "format": vo["format"],
        "hasLyric": true,
        "isFavorite": entry.is_favorite,
        "isCue": false,
        "accessStatus": 0,
        "audioSpec": vo["audioSpec"],
    });

    let mut data = vo;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("track".to_string(), track);
    }
    json!({
        "code": 0,
        "msg": "ok",
        "data": data,
    })
}

/// 构造 `/music/api/v1/lyric/list` 响应。
pub fn build_fnmusic_lyric_list_payload(guid: &str, lyric_text: &str) -> Value {
    let text = lyric_text.trim();
    if text.is_empty() {
        return json!({
            "code": 0,
            "msg": "ok",
            "data": { "list": [], "preferred": "" }
        });
    }
    let lyric_guid = make_aux_guid(&format!("{guid}:lyric"));
    let now = now_secs();
    json!({
        "code": 0,
        "msg": "ok",
        "data": {
            "list": [{
                "guid": lyric_guid,
                "content": text,
                "source": 2,
                "isLRC": true,
                "offset": 0,
                "createdAt": now,
                "updatedAt": now,
            }],
            "preferred": lyric_guid,
        }
    })
}

#[derive(Default, Serialize, Deserialize)]
struct RegistrySnapshot {
    entries: Vec<OnlineTrackEntry>,
}

struct RegistryInner {
    map: HashMap<String, OnlineTrackEntry>,
    order: VecDeque<String>,
}

pub struct TrackRegistry {
    inner: RwLock<RegistryInner>,
    persist_path: PathBuf,
}

impl TrackRegistry {
    pub fn load(data_dir: &Path) -> Self {
        let persist_path = data_dir.join("track-registry.json");
        let mut map = HashMap::new();
        let mut order = VecDeque::new();
        if let Ok(raw) = std::fs::read_to_string(&persist_path) {
            if let Ok(snap) = serde_json::from_str::<RegistrySnapshot>(&raw) {
                for entry in snap.entries {
                    order.push_back(entry.guid.clone());
                    map.insert(entry.guid.clone(), entry);
                }
            }
        }
        Self {
            inner: RwLock::new(RegistryInner { map, order }),
            persist_path,
        }
    }

    pub fn upsert_many(&self, entries: impl IntoIterator<Item = OnlineTrackEntry>) -> Vec<OnlineTrackEntry> {
        let mut guard = self.inner.write().unwrap();
        let mut out = Vec::new();
        for mut entry in entries {
            if let Some(existing) = guard.map.get(&entry.guid) {
                entry.is_favorite = existing.is_favorite;
                if entry.saved_path.is_none() {
                    entry.saved_path = existing.saved_path.clone();
                }
                if entry.cover_url.is_empty() && !existing.cover_url.is_empty() {
                    entry.cover_url = existing.cover_url.clone();
                }
            } else {
                guard.order.push_back(entry.guid.clone());
            }
            guard.map.insert(entry.guid.clone(), entry.clone());
            out.push(entry);
        }
        Self::evict_locked(&mut guard);
        let snapshot = Self::collect_snapshot(&guard);
        drop(guard);
        self.save_snapshot(&snapshot);
        out
    }

    pub fn get(&self, raw_guid: &str) -> Option<OnlineTrackEntry> {
        let guid = normalize_online_guid(raw_guid)?;
        self.inner.read().unwrap().map.get(&guid).cloned()
    }

    pub fn set_cover_url(&self, guid: &str, cover_url: String) {
        let Some(norm) = normalize_online_guid(guid) else {
            return;
        };
        let mut guard = self.inner.write().unwrap();
        if let Some(entry) = guard.map.get_mut(&norm) {
            entry.cover_url = cover_url;
        }
    }

    pub fn set_favorite(&self, raw_guid: &str, is_favorite: bool) -> Option<OnlineTrackEntry> {
        let guid = normalize_online_guid(raw_guid)?;
        let mut guard = self.inner.write().unwrap();
        let updated = if let Some(entry) = guard.map.get_mut(&guid) {
            entry.is_favorite = is_favorite;
            entry.updated_at = now_secs();
            Some(entry.clone())
        } else {
            None
        };
        let snapshot = Self::collect_snapshot(&guard);
        drop(guard);
        if updated.is_some() {
            self.save_snapshot(&snapshot);
        }
        updated
    }

    pub fn mark_saved_by_identity(&self, platform: &str, song_mid: &str, final_path: &str) {
        let guid = make_disguised_guid(platform, song_mid);
        let mut guard = self.inner.write().unwrap();
        let mut changed = false;
        if let Some(entry) = guard.map.get_mut(&guid) {
            entry.saved_path = Some(final_path.to_string());
            entry.updated_at = now_secs();
            changed = true;
        }
        let snapshot = if changed {
            Some(Self::collect_snapshot(&guard))
        } else {
            None
        };
        drop(guard);
        if let Some(snap) = snapshot {
            self.save_snapshot(&snap);
        }
    }

    pub fn list_favorites(&self) -> Vec<OnlineTrackEntry> {
        let guard = self.inner.read().unwrap();
        let mut favs: Vec<_> = guard
            .map
            .values()
            .filter(|e| e.is_favorite)
            .cloned()
            .collect();
        favs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        favs
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        let guard = self.inner.read().unwrap();
        let total = guard.map.len();
        let favs = guard.map.values().filter(|e| e.is_favorite).count();
        let saved = guard
            .map
            .values()
            .filter(|e| {
                e.saved_path
                    .as_deref()
                    .is_some_and(|p| Path::new(p).is_file())
            })
            .count();
        (total, favs, saved)
    }

    fn evict_locked(guard: &mut RegistryInner) {
        while guard.map.len() > MAX_EPHEMERAL_ENTRIES {
            let Some(front) = guard.order.pop_front() else {
                break;
            };
            let pinned = guard
                .map
                .get(&front)
                .is_some_and(|e| e.is_favorite || e.saved_path.is_some());
            if pinned {
                guard.order.push_back(front);
                // 防止全部都是 pinned 导致死循环
                if guard.order.len() <= guard.map.len() {
                    break;
                }
            } else {
                guard.map.remove(&front);
            }
        }
    }

    fn collect_snapshot(guard: &RegistryInner) -> RegistrySnapshot {
        let entries = guard
            .order
            .iter()
            .filter_map(|g| guard.map.get(g).cloned())
            .collect();
        RegistrySnapshot { entries }
    }

    fn save_snapshot(&self, snapshot: &RegistrySnapshot) {
        if let Ok(bytes) = serde_json::to_vec(snapshot) {
            let tmp = self.persist_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                #[cfg(windows)]
                if self.persist_path.exists() {
                    let _ = std::fs::copy(&tmp, &self.persist_path);
                    let _ = std::fs::remove_file(&tmp);
                    return;
                }
                let _ = std::fs::rename(&tmp, &self.persist_path);
            }
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disguised_guid_is_32_lowercase_hex_and_normalizes_variants() {
        let guid = make_disguised_guid("kuwo", "228908");
        assert_eq!(guid.len(), 32);
        assert!(guid.starts_with("f07d"));
        assert!(guid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        assert_eq!(normalize_online_guid(&guid).as_deref(), Some(guid.as_str()));
        assert_eq!(
            normalize_online_guid(&format!("track_{guid}")).as_deref(),
            Some(guid.as_str())
        );
        assert_eq!(
            normalize_online_guid(&format!("{guid}:album")).as_deref(),
            Some(guid.as_str())
        );
        // 官方本地曲目 GUID 不带 f07d 魔数，不会被误判为在线曲目
        assert!(normalize_online_guid("0123456789abcdef0123456789abcdef").is_none());
    }
}
