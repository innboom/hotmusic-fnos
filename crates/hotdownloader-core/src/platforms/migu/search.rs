//! 咪咕音乐单曲搜索接口（支持 `MIGUM3.0 search_all.do` 与 H5 `scr_search_tag` 双路回退）。

use reqwest::Url;
use serde_json::{json, Value};

use super::parser::parse_song;

pub async fn search_songs(
    separator: &str,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let kw = keyword.trim();
    if kw.is_empty() || page == 0 || limit == 0 {
        return Err("无效的咪咕搜索参数".into());
    }

    let mut errors = Vec::new();
    for base in [
        "https://c.musicapp.migu.cn/v1.0/content/search_all.do",
        "http://pd.musicapp.migu.cn/MIGUM3.0/v1.0/content/search_all.do",
    ] {
        match search_via_app_api(base, separator, kw, page, limit).await {
            Ok(out) => return Ok(out),
            Err(e) => errors.push(e),
        }
    }

    match search_via_h5_api(separator, kw, page, limit).await {
        Ok(out) => Ok(out),
        Err(e) => {
            errors.push(e);
            Err(format!("咪咕搜索失败: {}", errors.join("；")))
        }
    }
}

async fn search_via_app_api(
    endpoint: &str,
    separator: &str,
    keyword: &str,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let switch = r#"{"song":1,"album":0,"singer":0,"tagSong":0,"mvSong":0,"songlist":0,"bestShow":1}"#;
    let page_s = page.to_string();
    let limit_s = limit.to_string();
    let url = Url::parse_with_params(
        endpoint,
        &[
            ("ua", "Android_migu"),
            ("version", "5.0.1"),
            ("text", keyword),
            ("pageNo", page_s.as_str()),
            ("pageSize", limit_s.as_str()),
            ("searchSwitch", switch),
        ],
    )
    .map_err(|e| format!("构造咪咕 URL 失败: {e}"))?;

    let resp = super::super::CLIENT
        .get(url)
        .header("ua", "Android_migu")
        .header("channel", "0146951")
        .header("Referer", "https://m.music.migu.cn/")
        .send()
        .await
        .map_err(|e| format!("网络错误: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HTTP 错误: {e}"))?;

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 JSON 失败: {e}"))?;
    let code = data["code"].as_str().unwrap_or("");
    if !code.is_empty() && code != "000000" {
        return Err(format!(
            "接口返回 code={code} ({})",
            data["info"].as_str().unwrap_or("")
        ));
    }
    let result_node = &data["songResultData"];
    let rows = result_node["result"]
        .as_array()
        .or_else(|| result_node["resultList"].as_array())
        .ok_or("缺少 songResultData.result")?;

    let mut songs = Vec::new();
    for item in rows {
        if let Some(arr) = item.as_array() {
            for sub in arr {
                if let Some(parsed) = parse_song(sub, separator) {
                    songs.push(parsed);
                }
            }
        } else if let Some(parsed) = parse_song(item, separator) {
            songs.push(parsed);
        }
    }

    let total = result_node["totalCount"]
        .as_u64()
        .or_else(|| result_node["totalCount"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(songs.len() as u64);
    let has_more = (page as u64) * (limit as u64) < total && !songs.is_empty();
    Ok(json!({
        "songs": songs,
        "has_more": has_more,
        "total": total,
    })
    .to_string())
}

async fn search_via_h5_api(
    separator: &str,
    keyword: &str,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let page_s = page.to_string();
    let limit_s = limit.to_string();
    let url = Url::parse_with_params(
        "https://m.music.migu.cn/migu/remoting/scr_search_tag",
        &[
            ("keyword", keyword),
            ("type", "2"),
            ("pgc", page_s.as_str()),
            ("rows", limit_s.as_str()),
        ],
    )
    .map_err(|e| format!("构造咪咕 H5 URL 失败: {e}"))?;

    let resp = super::super::CLIENT
        .get(url)
        .header("Referer", "https://m.music.migu.cn/")
        .send()
        .await
        .map_err(|e| format!("H5 网络错误: {e}"))?
        .error_for_status()
        .map_err(|e| format!("H5 HTTP 错误: {e}"))?;

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 H5 JSON 失败: {e}"))?;
    let rows = data["musics"].as_array().ok_or("缺少 musics 列表")?;
    let songs: Vec<Value> = rows
        .iter()
        .filter_map(|item| parse_song(item, separator))
        .collect();
    let total = data["pgt"]
        .as_u64()
        .or_else(|| data["pgt"].as_str().and_then(|s| s.parse().ok()))
        .map(|pages| pages.saturating_mul(limit as u64))
        .unwrap_or(songs.len() as u64);
    let has_more = (page as u64) * (limit as u64) < total && !songs.is_empty();
    Ok(json!({
        "songs": songs,
        "has_more": has_more,
        "total": total,
    })
    .to_string())
}
