//! 咪咕音乐歌词获取模块（支持 `getLyric` 与 `resourceinfo.do` 双路兜底）。

use reqwest::Url;
use serde_json::Value;

use crate::platforms::lyric::{auxiliary_lrc, LyricData, LyricTracks};

pub async fn get_lyric_by_copyright_id(copyright_id: &str) -> Result<LyricData, String> {
    let tracks = get_lyric_tracks(copyright_id, true).await?;
    Ok(tracks.original)
}

pub(crate) async fn get_lyric_tracks(
    copyright_id: &str,
    include_translation: bool,
) -> Result<LyricTracks, String> {
    let cid = copyright_id.trim();
    if cid.is_empty() || !cid.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Ok(LyricTracks::default());
    }

    if let Ok(url) = Url::parse_with_params(
        "https://music.migu.cn/v3/api/music/audioPlayer/getLyric",
        &[("copyrightId", cid)],
    ) {
        if let Ok(resp) = super::super::CLIENT
            .get(url)
            .header("Referer", "https://music.migu.cn/")
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                let lrc = v["lyric"].as_str().unwrap_or("").trim().to_string();
                let tlrc = v["translatedLyric"]
                    .as_str()
                    .or_else(|| v["slyric"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !lrc.is_empty() {
                    let translation = if include_translation && !tlrc.is_empty() {
                        auxiliary_lrc(&tlrc)
                    } else {
                        Vec::new()
                    };
                    return Ok(LyricTracks {
                        original: LyricData {
                            lrc: Some(lrc.clone()),
                            raw: Some(lrc),
                            ..Default::default()
                        },
                        translation,
                        ..Default::default()
                    });
                }
            }
        }
    }

    if let Ok(url) = Url::parse_with_params(
        "https://c.musicapp.migu.cn/MIGUM2.0/v1.0/content/resourceinfo.do",
        &[("copyrightId", cid), ("resourceType", "2")],
    ) {
        if let Ok(resp) = super::super::CLIENT
            .get(url)
            .header("ua", "Android_migu")
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(first) = v["resource"].as_array().and_then(|a| a.first()) {
                    if let Some(lyric_url) = first["lyricUrl"]
                        .as_str()
                        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    {
                        if let Ok(lrc_resp) = super::super::CLIENT.get(lyric_url).send().await {
                            if let Ok(text) = lrc_resp.text().await {
                                let trimmed = text.trim().to_string();
                                if !trimmed.is_empty() {
                                    return Ok(LyricTracks {
                                        original: LyricData {
                                            lrc: Some(trimmed.clone()),
                                            raw: Some(trimmed),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 咪咕无公开歌词时不阻断音频标签写入
    Ok(LyricTracks::default())
}
