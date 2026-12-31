use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};

use crate::download::decryption::{self, DecryptContext};
use crate::download::engine::TaskController;
use crate::download::ports::DownloadProgressSink;

const DOWNLOAD_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// 下载专用客户端不设置总超时，大文件只限制连接和单次读取等待时间。
static DOWNLOAD_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn download_client() -> &'static reqwest::Client {
    DOWNLOAD_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(DOWNLOAD_USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(120))
            .build()
            .expect("Failed to create download HTTP client")
    })
}

/// 按音频直链所属域名匹配对应平台 Referer；第三方自定义音源域名不发送异站 Referer 以免触发防盗链 403。
pub fn referer_for_download_url(url: &str) -> Option<&'static str> {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))?;
    if host == "qq.com" || host.ends_with(".qq.com") || host.ends_with(".gtimg.cn") {
        Some("https://y.qq.com/")
    } else if host == "163.com"
        || host.ends_with(".163.com")
        || host == "126.net"
        || host.ends_with(".126.net")
    {
        Some("https://music.163.com/")
    } else if host == "migu.cn" || host.ends_with(".migu.cn") {
        Some("https://music.migu.cn/")
    } else if host == "kuwo.cn" || host.ends_with(".kuwo.cn") {
        Some("https://www.kuwo.cn/")
    } else if host == "kugou.com" || host.ends_with(".kugou.com") {
        Some("https://www.kugou.com/")
    } else {
        None
    }
}

/// 使用当前已写入字节数请求 HTTP Range；临时请求错误最多尝试三次。
/// 返回原始响应，以便文件适配器处理普通路径或 Android SAF 文件。
pub async fn request_download_response(
    url: &str,
    downloaded: u64,
    task_id: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut attempt = 0;
    loop {
        let mut request = download_client().get(url);
        if let Some(referer) = referer_for_download_url(url) {
            request = request.header("Referer", referer);
        }
        if downloaded > 0 {
            request = request.header(RANGE, format!("bytes={downloaded}-"));
        }

        match request.send().await {
            Ok(response) => return Ok(response),
            Err(error) => {
                attempt += 1;
                log::warn!("任务 {task_id} 下载请求失败 (尝试 {attempt}/3): {error}");
                if is_retryable_network_error(&error) && attempt < 3 {
                    // 两次等待依次为 1 秒、2 秒，第三次失败直接交给 worker 上报。
                    tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
                } else {
                    return Err(error);
                }
            }
        }
    }
}

/// reqwest 错误分类留在传输核心，平台接口返回的字符串错误另由链接模块判断。
pub fn is_retryable_network_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || (error.is_request() && !error.is_body())
}

/// worker 根据响应决定是否重新打开文件、继续流写入或上报错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseAction {
    Stream { total: u64 },
    RestartFromBeginning { total: u64 },
    InvalidRange,
    AlreadyComplete,
    LinkExpired,
    HttpError(u16),
}

/// 一次 HTTP 响应读取结束后，worker 据此决定完成、等待恢复或重新获取链接。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamOutcome {
    Completed,
    Paused,
    Canceled,
    Retry,
    Failed,
}

/// 单次响应流处理期间不变的任务信息与输出端口。
pub struct StreamWriteContext<'a> {
    pub total: u64,
    pub decrypt_context: &'a DecryptContext,
    pub controller: &'a TaskController,
    pub progress_sink: &'a dyn DownloadProgressSink,
    pub task_id: &'a str,
}

/// 把响应流按文件绝对偏移解密并写入目标。文件可以是普通文件，也可以是 SAF 适配器打开的文件。
/// 文件的创建和重新打开仍由上层负责，因为 Android SAF 需要平台授权及 URI。
pub async fn write_response_stream<W: Write + Send>(
    response: reqwest::Response,
    writer: &mut W,
    downloaded: &mut u64,
    stream_retries: &mut u32,
    context: StreamWriteContext<'_>,
) -> StreamOutcome {
    let StreamWriteContext {
        total,
        decrypt_context,
        controller,
        progress_sink,
        task_id,
    } = context;
    let exact_total = response_reported_total(&response);
    let mut stream = response.bytes_stream();
    let mut last_report = Instant::now();
    let mut last_downloaded = *downloaded;
    let mut speed_samples = VecDeque::with_capacity(5);

    loop {
        if controller.cancel_token.is_cancelled() {
            return StreamOutcome::Canceled;
        }
        if controller.pause_flag.load(Ordering::SeqCst) {
            return StreamOutcome::Paused;
        }

        // 读取网络数据期间也响应取消，不让移除任务长期等待读取超时。
        let chunk_result = tokio::select! {
            _ = controller.cancel_token.cancelled() => return StreamOutcome::Canceled,
            chunk = stream.next() => chunk,
        };
        let chunk = match chunk_result {
            Some(Ok(bytes)) => bytes,
            Some(Err(error)) => {
                log::error!("任务 {task_id} 读取流错误: {error}");
                return retry_or_fail(
                    stream_retries,
                    progress_sink,
                    task_id,
                    &format!("读取流错误: {error}"),
                );
            }
            None => {
                // 当响应头明确声明了 Content-Length / Content-Range 时，严格按真实总字节数判定是否提前断流；
                // 若第三方自定义音源采用无 Content-Length 的 chunked 流，其实际字节数可能与搜索平台预估的 fallback_size 不同，
                // 只要成功接收到非空音频数据即以 chunked 正常 EOF 为准。
                if let Some(expected) = exact_total {
                    if *downloaded < expected {
                        return retry_or_fail(
                            stream_retries,
                            progress_sink,
                            task_id,
                            "下载流提前结束，请重试",
                        );
                    }
                } else if *downloaded == 0 && total > 0 {
                    return retry_or_fail(
                        stream_retries,
                        progress_sink,
                        task_id,
                        "下载流提前结束，请重试",
                    );
                }
                return flush_completed(writer, progress_sink, task_id);
            }
        };

        let mut chunk_data = chunk.to_vec();
        let chunk_len = chunk_data.len() as u64;
        decryption::decrypt_chunk(decrypt_context, &mut chunk_data, *downloaded);
        if let Err(error) = writer.write_all(&chunk_data) {
            log::error!("写入文件错误: {error}");
            progress_sink.error(task_id, &format!("写入文件失败: {error}"));
            return StreamOutcome::Failed;
        }
        *downloaded += chunk_len;

        let now = Instant::now();
        let elapsed = now - last_report;
        if elapsed >= Duration::from_millis(500) {
            let instant_speed =
                ((*downloaded - last_downloaded) as f64 / elapsed.as_secs_f64()) as u64;
            speed_samples.push_back(instant_speed);
            if speed_samples.len() > 5 {
                speed_samples.pop_front();
            }
            let average_speed = speed_samples.iter().sum::<u64>() / speed_samples.len() as u64;
            progress_sink.progress(task_id, *downloaded, total, average_speed);
            last_report = now;
            last_downloaded = *downloaded;
        }

        if let Some(expected) = exact_total {
            if *downloaded >= expected {
                return flush_completed(writer, progress_sink, task_id);
            }
        }
    }
}

/// 流错误累计最多重试两次；第三次必须进入明确的错误状态。
fn retry_or_fail(
    stream_retries: &mut u32,
    progress_sink: &dyn DownloadProgressSink,
    task_id: &str,
    message: &str,
) -> StreamOutcome {
    if *stream_retries < 2 {
        *stream_retries += 1;
        StreamOutcome::Retry
    } else {
        progress_sink.error(task_id, message);
        StreamOutcome::Failed
    }
}

/// 只有缓冲区真正写入成功后，才能将传输视为完成。
fn flush_completed<W: Write>(
    writer: &mut W,
    progress_sink: &dyn DownloadProgressSink,
    task_id: &str,
) -> StreamOutcome {
    if let Err(error) = writer.flush() {
        log::error!("刷新文件缓冲区失败: {error}");
        progress_sink.error(task_id, &format!("刷新文件缓冲区失败: {error}"));
        StreamOutcome::Failed
    } else {
        StreamOutcome::Completed
    }
}

/// 提取 HTTP 响应头真实声明的文件总长度（缺失时返回 `None`，与元数据预估 `fallback_size` 区分）。
pub fn response_reported_total(response: &reqwest::Response) -> Option<u64> {
    let content_range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok());
    if let Some(range) = content_range {
        range
            .rsplit('/')
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|size| *size > 0)
    } else {
        content_length
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|size| *size > 0)
    }
}

/// 校验 HTTP 200/206 响应是否为有效音频流：
/// - 拦截伪装成 200 OK 的 HTML / JSON / 纯文本错误页或 404 跳转页；
/// - 当请求无损档位（非加密源）时，拦截第三方音源通过 302 重定向或网关静默返回的有损音频流，以便触发自动降级。
pub fn validate_audio_http_response(
    response: &reqwest::Response,
    expected_lossless: bool,
    is_encrypted: bool,
) -> Result<(), String> {
    let final_url = response.url();
    let lower_full = final_url.as_str().to_ascii_lowercase();
    if lower_full.contains("music.163.com/404") {
        return Err("音源链接重定向至 404 无效页面".into());
    }

    let base_ct = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if matches!(
        base_ct.as_str(),
        "text/html"
            | "application/json"
            | "text/plain"
            | "application/xml"
            | "text/xml"
            | "application/javascript"
    ) {
        return Err(format!("音源返回了非音频错误响应 ({base_ct})"));
    }

    if expected_lossless && !is_encrypted {
        if matches!(
            base_ct.as_str(),
            "audio/mpeg"
                | "audio/mp3"
                | "audio/mp4"
                | "audio/x-m4a"
                | "audio/m4a"
                | "audio/aac"
                | "audio/aacp"
                | "audio/ogg"
                | "audio/vorbis"
                | "audio/opus"
        ) {
            return Err(format!(
                "音源实际返回了有损音频流 ({base_ct})，与所选无损音质不符"
            ));
        }

        let lower_path = final_url.path().to_ascii_lowercase();
        let path_lossy = [".mp3", ".m4a", ".aac", ".ogg", ".oga", ".wma"]
            .iter()
            .any(|ext| lower_path.ends_with(ext));
        let query_lossy = final_url
            .query()
            .map(|q| {
                let lq = q.to_ascii_lowercase();
                let has_lossless = ["format$flac", "format=flac", ".flac", "ext=flac", ".wav", ".ape"]
                    .iter()
                    .any(|m| lq.contains(m));
                !has_lossless
                    && [
                        "format$mp3",
                        "format=mp3",
                        "ext=mp3",
                        "type=mp3",
                        ".mp3",
                        "format$m4a",
                        "format=m4a",
                        "ext=m4a",
                        "type=m4a",
                        ".m4a",
                        "format$aac",
                        "format=aac",
                        "ext=aac",
                        ".aac",
                        "format$ogg",
                        "format=ogg",
                        "ext=ogg",
                        ".ogg",
                    ]
                    .iter()
                    .any(|m| lq.contains(m))
            })
            .unwrap_or(false);
        if path_lossy || query_lossy {
            return Err("音源重定向至有损格式直链，与所选无损音质不符".into());
        }
    }

    Ok(())
}

/// 从真实 HTTP 响应提取状态与头部，判断续传是否安全。
pub fn classify_http_response(
    response: &reqwest::Response,
    downloaded: u64,
    fallback_size: u64,
) -> ResponseAction {
    let content_range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok());
    classify_response(
        response.status().as_u16(),
        content_range,
        content_length,
        downloaded,
        fallback_size,
    )
}

/// 与运行时无关的 HTTP 响应规则。原有 416 行为视为文件已下载完成。
pub fn classify_response(
    status: u16,
    content_range: Option<&str>,
    content_length: Option<&str>,
    downloaded: u64,
    fallback_size: u64,
) -> ResponseAction {
    // Content-Range 的末尾为整个文件大小；缺失或无效时退回 Content-Length/任务快照。
    let reported_size = if let Some(range) = content_range {
        range
            .rsplit('/')
            .next()
            .and_then(|value| value.parse().ok())
    } else {
        content_length.and_then(|value| value.parse().ok())
    };
    let total = reported_size
        .filter(|size| *size > 0)
        .unwrap_or(fallback_size);

    // CDN 忽略 Range 时返回完整 200，继续追加会把两份音频拼在一起。
    if downloaded > 0 && status == 200 {
        return ResponseAction::RestartFromBeginning { total };
    }

    if downloaded > 0 && status == 206 {
        let range_start = content_range
            .and_then(|value| value.strip_prefix("bytes "))
            .and_then(|value| value.split('-').next())
            .and_then(|value| value.parse::<u64>().ok());
        if range_start != Some(downloaded) {
            return ResponseAction::InvalidRange;
        }
    }

    if status == 416 {
        return ResponseAction::AlreadyComplete;
    }
    if matches!(status, 403 | 404 | 410) {
        return ResponseAction::LinkExpired;
    }
    if (400..600).contains(&status) {
        return ResponseAction::HttpError(status);
    }

    ResponseAction::Stream { total }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::{classify_response, retry_or_fail, ResponseAction, StreamOutcome};
    use crate::download::ports::DownloadProgressSink;

    #[derive(Default)]
    struct RecordingProgressSink {
        errors: Mutex<Vec<String>>,
    }

    impl DownloadProgressSink for RecordingProgressSink {
        fn progress(&self, _task_id: &str, _downloaded: u64, _total: u64, _speed: u64) {}
        fn file_complete(&self, _task_id: &str) {}
        fn completed(&self, _task_id: &str, _final_path: &str, _saf_folder_uri: Option<String>) {}
        fn error(&self, _task_id: &str, message: &str) {
            self.errors.lock().unwrap().push(message.to_string());
        }
        fn link_expired(&self, _task_id: &str, _current_offset: u64) {}
        fn metadata_error(&self, _task_id: &str, _message: &str) {}
    }

    #[test]
    fn ignored_range_requires_reopening_file_from_zero() {
        assert_eq!(
            classify_response(200, None, Some("100"), 30, 100),
            ResponseAction::RestartFromBeginning { total: 100 }
        );
    }

    #[test]
    fn partial_response_must_start_at_requested_offset() {
        assert_eq!(
            classify_response(206, Some("bytes 10-99/100"), None, 30, 100),
            ResponseAction::InvalidRange
        );
        assert_eq!(
            classify_response(206, Some("bytes 30-99/100"), Some("70"), 30, 70),
            ResponseAction::Stream { total: 100 }
        );
    }

    #[test]
    fn expired_link_and_unknown_size_follow_existing_contract() {
        assert_eq!(
            classify_response(403, None, None, 12, 100),
            ResponseAction::LinkExpired
        );
        assert_eq!(
            classify_response(416, None, None, 100, 100),
            ResponseAction::AlreadyComplete
        );
        assert_eq!(
            classify_response(200, None, None, 0, 500),
            ResponseAction::Stream { total: 500 }
        );
    }

    #[test]
    fn repeated_stream_failure_reports_terminal_error() {
        let sink = RecordingProgressSink::default();
        let mut retries = 0;

        assert_eq!(
            retry_or_fail(&mut retries, &sink, "task", "断流"),
            StreamOutcome::Retry
        );
        assert_eq!(
            retry_or_fail(&mut retries, &sink, "task", "断流"),
            StreamOutcome::Retry
        );
        assert_eq!(
            retry_or_fail(&mut retries, &sink, "task", "断流"),
            StreamOutcome::Failed
        );
        assert_eq!(retries, 2);
        assert_eq!(sink.errors.lock().unwrap().as_slice(), ["断流"]);
    }

    #[test]
    fn referer_matches_platform_domain_and_omits_foreign_referer_for_third_party_sources() {
        assert_eq!(
            super::referer_for_download_url("https://isure6.stream.qqmusic.qq.com/F0M0.mflac"),
            Some("https://y.qq.com/")
        );
        assert_eq!(
            super::referer_for_download_url("http://m801.music.126.net/audio/test.flac"),
            Some("https://music.163.com/")
        );
        assert_eq!(
            super::referer_for_download_url("https://freetyst.nf.migu.cn/public/test.flac"),
            Some("https://music.migu.cn/")
        );
        assert_eq!(
            super::referer_for_download_url("https://er.sycdn.kuwo.cn/resource/test.flac"),
            Some("https://www.kuwo.cn/")
        );
        assert_eq!(
            super::referer_for_download_url("https://cdn.custom-lx-source.example/stream?id=1"),
            None
        );
    }
}
