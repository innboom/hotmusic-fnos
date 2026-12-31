//! 咪咕音乐原生取链兜底模块（高清/无损主要通过导入的洛雪 `mg` 自定义源或第三方 HTTP 音源解析）。

use reqwest::{Client, Url};
use serde_json::Value;

pub fn parse_migu_filename(filename: &str) -> Result<(&str, &str, &str), String> {
    let (stem, _ext) = filename
        .rsplit_once('.')
        .ok_or("无效的咪咕音质文件名")?;
    let mut parts = stem.splitn(3, '_');
    let cid = parts.next().unwrap_or("");
    let content_id = parts.next().unwrap_or("");
    let quality = parts.next().unwrap_or("");
    if cid.is_empty() || content_id.is_empty() || quality.is_empty() {
        return Err("无效的咪咕音源标识".into());
    }
    Ok((cid, content_id, quality))
}

pub async fn get_download_link(
    client: &Client,
    _song_mid: &str,
    filename: &str,
) -> Result<(String, String), String> {
    let (copyright_id, content_id, quality) = parse_migu_filename(filename)?;
    let tone_flag = match quality {
        "128kmp3" => "PQ",
        "320kmp3" => "HQ",
        "flac" => "SQ",
        "hires" => "ZQ",
        _ => return Err("当前音源不支持该咪咕音质档位".into()),
    };

    let url = Url::parse_with_params(
        "https://c.musicapp.migu.cn/MIGUM3.0/strategy/listen-url/v2.3",
        &[
            ("copyrightId", copyright_id),
            ("contentId", content_id),
            ("resourceType", "2"),
            ("netType", "01"),
            ("toneFlag", tone_flag),
        ],
    )
    .map_err(|e| format!("构造咪咕取链 URL 失败: {e}"))?;

    let resp = client
        .get(url)
        .header("ua", "Android_migu")
        .header("channel", "0146951")
        .header("Referer", "https://m.music.migu.cn/")
        .send()
        .await
        .map_err(|e| format!("网络错误: {e}"))?;

    if !resp.status().is_success() {
        return Err("咪咕官方直连受限，请在「自定义音源」中导入支持咪咕 (mg) 的洛雪或第三方音源".into());
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|_| "咪咕未返回有效直链，请配置支持咪咕 (mg) 的自定义音源".to_string())?;
    let play_url = v["data"]["url"]
        .as_str()
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .ok_or("咪咕当前音质需通过自定义音源解析")?;

    let actual_fmt = v["data"]["audioFormatType"].as_str().unwrap_or("");
    if !actual_fmt.is_empty() && actual_fmt != tone_flag {
        return Err(format!("咪咕官方接口未下发 {quality} 档位（实际返回 {actual_fmt}）"));
    }

    Ok((play_url.to_string(), String::new()))
}
