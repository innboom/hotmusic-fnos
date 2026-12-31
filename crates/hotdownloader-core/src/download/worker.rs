use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::Ordering;

use super::decryption;
use super::fallback::{FallbackOutcome, QUALITY_EXHAUSTED};
use crate::download::config::DownloadConfig;
use crate::download::context::TaskContext;
use crate::download::engine::TaskController;
use crate::download::link::fetch_download_link_with_retry;
use crate::download::path::resolve_download_path;
use crate::download::ports::{DownloadWorkerPorts, FileOpenRequest, PostprocessRequest};
use crate::download::transfer::{
    classify_http_response, request_download_response, validate_audio_http_response,
    write_response_stream, ResponseAction, StreamOutcome, StreamWriteContext,
};

fn is_expected_lossless_quality(quality: &str, quality_filename: &str) -> bool {
    let ext = std::path::Path::new(quality_filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(quality, "flac" | "hires" | "臻品母带" | "超清母带" | "ape")
        || matches!(ext.as_str(), "flac" | "mflac" | "ape" | "wav")
}

/// 从落盘音频文件头部魔数识别真实容器扩展名（无法识别的合成测试数据返回 `None` 保持原路径不变）。
pub fn detect_audio_extension_from_magic(path: &str) -> Option<&'static str> {
    use std::io::Read;
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 16];
    let n = f.read(&mut buf).ok()?;
    if n < 4 {
        return None;
    }
    if &buf[..4] == b"fLaC" {
        return Some("flac");
    }
    if n >= 8 && &buf[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if &buf[..4] == b"OggS" {
        return Some("ogg");
    }
    if &buf[..4] == b"MAC " {
        return Some("ape");
    }
    if n >= 12 && &buf[..4] == b"RIFF" && &buf[8..12] == b"WAVE" {
        return Some("wav");
    }
    if &buf[..3] == b"ID3"
        || (buf[0] == 0xFF
            && (buf[1] & 0xE0) == 0xE0
            && (buf[1] & 0x18) != 0x08
            && (buf[1] & 0x06) != 0x00
            && (buf[2] & 0xF0) != 0xF0)
    {
        return Some("mp3");
    }
    None
}

/// 与 Tauri 无关的完整下载任务循环。运行时提供设置、链接、文件、状态和收尾端口。
/// 返回任务是否成功完成，供调度器决定是否清理任务上下文。
pub async fn download_task(
    mut ctx: TaskContext,
    controller: TaskController,
    config: DownloadConfig,
    ports: DownloadWorkerPorts<'_>,
) -> bool {
    let DownloadWorkerPorts {
        quality_fallback,
        link_provider,
        progress_sink,
        file_opener,
        file_deleter,
        postprocessor,
    } = ports;
    // 1. 构建初始保存路径；降级后使用新品质已持久化的路径。
    // 创建任务时已经确定目标路径；Android SAF 任务需保留 URI 上下文，
    // 否则重试时会把相对文件名当成本地文件系统路径。
    let (is_saf, mut download_dir, saf_folder_uri) = if !ctx.save_path.is_empty() {
        if config.download_dir == "saf://"
            && cfg!(target_os = "android")
            && config.saf_folder_uri.is_some()
        {
            (true, ctx.save_path.clone(), config.saf_folder_uri.clone())
        } else {
            (false, ctx.save_path.clone(), None)
        }
    } else {
        match resolve_download_path(
            &config.download_dir,
            &config.naming_template,
            config.saf_folder_uri.as_deref(),
            &ctx.song_info,
            &ctx.quality_filename,
        ) {
            Ok(path) => path,
            Err(error) => {
                progress_sink.error(&ctx.task_id, &error);
                return false;
            }
        }
    };

    log::info!("任务 {} 开始下载，文件路径: {}", ctx.task_id, download_dir);

    // 2. 创建目录并验证（仅普通模式需要）
    if !is_saf {
        if let Err(error) = file_opener.prepare_parent(&download_dir) {
            log::error!("创建下载目录失败: {}", error);
            progress_sink.error(
                &ctx.task_id,
                &crate::adapters::local::download_file::describe_io_error(
                    &error,
                    "下载目录无法访问",
                ),
            );
            return false;
        }
    }

    // 3. 初始化已下载偏移量
    let mut downloaded = ctx.downloaded_offset;

    // 4. 链接与解密密钥（每次循环可能重新获取）
    let mut url = String::new();
    let mut key = String::new();

    // 5. 文件句柄（使用 BufWriter 提升写入性能）
    let mut file: Option<BufWriter<File>> = None;

    let mut saf_file_uri: Option<String> = None;

    // 流错误重试计数跨重新获取链接保留，防止持续断流造成无限重试。
    let mut stream_retries: u32 = 0;

    let mut completed_ok = false; // 标记下载是否真正完成
    let mut attempted = std::collections::HashSet::from([ctx.quality.clone()]);

    // 下载循环
    'download: loop {
        // 检查取消
        if controller.cancel_token.is_cancelled() {
            break 'download;
        }

        // 初始暂停等待（使用统一的辅助函数）
        while controller.pause_flag.load(Ordering::SeqCst) {
            if controller.wait_for_resume_or_cancel().await {
                break 'download; // 任务被取消
            }
        }

        // 如果没有有效链接，实时获取（首次进入或暂停恢复后）
        if url.is_empty() {
            let link_result = tokio::select! {
                biased;
                _ = controller.cancel_token.cancelled() => break 'download,
                result = fetch_download_link_with_retry(
                    link_provider,
                    &ctx.song_mid,
                    &ctx.quality_filename,
                    &ctx.task_id,
                    ctx.platform,
                ) => result,
            };
            match link_result {
                Ok((new_url, new_key)) => {
                    url = new_url;
                    key = new_key;
                    log::info!("任务 {} 获取到新下载链接", ctx.task_id);
                }
                Err(e) => {
                    if e.starts_with(super::queue::QUEUE_PAUSED) {
                        if let Some(queue) = link_provider.queue_control() {
                            queue.remember_paused(&ctx.task_id);
                        }
                        progress_sink.paused(&ctx.task_id, &e);
                        break 'download;
                    }
                    if controller.pause_flag.load(Ordering::SeqCst)
                        && controller.wait_for_resume_or_cancel().await
                    {
                        break 'download;
                    }
                    if let Some(fallback) = quality_fallback.filter(|_| {
                        !e.contains("凭据")
                            && !e.contains("凭证")
                            && !e.contains("登录")
                            && !crate::download::link::is_retryable_link_error(&e)
                            && !e.starts_with("取链接口 HTTP 错误")
                    }) {
                        // 关闭旧文件后才能切换品质；旧片段保留，下一品质从零另存。
                        drop(file.take());
                        let result = tokio::select! {
                            biased;
                            _ = controller.cancel_token.cancelled() => break 'download,
                            result = fallback.next(&ctx, &config) => result,
                        };
                        match result {
                            Ok(FallbackOutcome::Next(next)) => {
                                if !attempted.insert(next.quality.clone()) {
                                    progress_sink
                                        .error(&ctx.task_id, "音质降级出现重复候选，已停止");
                                    break 'download;
                                }
                                log::info!(
                                    "任务 {} 获取 {} 链接失败，降级至 {}",
                                    ctx.task_id,
                                    ctx.quality,
                                    next.quality
                                );
                                ctx = *next;
                                download_dir = ctx.save_path.clone();
                                downloaded = 0;
                                stream_retries = 0;
                                saf_file_uri = None;
                                *controller.final_path.lock().await = None;
                                if !is_saf && file_opener.prepare_parent(&download_dir).is_err() {
                                    progress_sink.error(&ctx.task_id, "下载目录无法访问");
                                    break 'download;
                                }
                                continue 'download;
                            }
                            Ok(FallbackOutcome::Exhausted) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!(
                                        "{QUALITY_EXHAUSTED}，最后音质 {} 获取链接失败: {e}",
                                        ctx.quality
                                    ),
                                );
                                break 'download;
                            }
                            Err(error) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!("切换音质失败: {error}；原错误: {e}"),
                                );
                                break 'download;
                            }
                            Ok(FallbackOutcome::Disabled) => {}
                        }
                    }
                    // 将具体错误信息发送到前端，便于用户了解失败原因
                    log::error!("任务 {} 最终获取下载链接失败: {}", ctx.task_id, e);
                    progress_sink.error(&ctx.task_id, &format!("获取下载链接失败: {}", e));
                    break 'download;
                }
            }
        }

        // 文件名和 ekey 一并交给核心，续传时解密器仍按绝对字节偏移工作。
        let decrypt_ctx = decryption::init_for_filename(&ctx.quality_filename, &key);

        // 打开/续传文件
        if file.is_none() {
            let request = FileOpenRequest {
                task_id: &ctx.task_id,
                file_path: &download_dir,
                is_saf,
                saf_folder_uri: saf_folder_uri.as_deref(),
                downloaded,
            };
            match file_opener.open(request, progress_sink).await {
                Some(opened) => {
                    // 文件可能比持久化偏移短，适配器会清空文件并把偏移重置为零。
                    downloaded = opened.downloaded;
                    saf_file_uri = opened.saf_file_uri;
                    file = Some(opened.writer);

                    // 更新 final_path：SAF 模式为 URI，普通模式为普通路径
                    if is_saf {
                        if let Some(uri) = saf_file_uri.clone() {
                            *controller.final_path.lock().await = Some(uri);
                        }
                    } else {
                        *controller.final_path.lock().await = Some(download_dir.clone());
                    }
                }
                None => break 'download,
            }
        }

        // 请求重试、Range 头及响应校验均由核心处理；这里执行需要文件适配器的动作。
        let response = match request_download_response(&url, downloaded, &ctx.task_id).await {
            Ok(response) => response,
            Err(error) => {
                if downloaded == 0 {
                    if let Some(fallback) = quality_fallback {
                        drop(file.take());
                        if !is_saf
                            && std::fs::metadata(&download_dir)
                                .map(|m| m.len() == 0)
                                .unwrap_or(false)
                        {
                            let _ = file_deleter.remove(&download_dir).await;
                        }
                        let fb_res = tokio::select! {
                            biased;
                            _ = controller.cancel_token.cancelled() => break 'download,
                            result = fallback.next(&ctx, &config) => result,
                        };
                        match fb_res {
                            Ok(FallbackOutcome::Next(next)) => {
                                if !attempted.insert(next.quality.clone()) {
                                    progress_sink
                                        .error(&ctx.task_id, "音质降级出现重复候选，已停止");
                                    break 'download;
                                }
                                log::info!(
                                    "任务 {} 下载 {} 请求失败 ({})，降级至 {}",
                                    ctx.task_id,
                                    ctx.quality,
                                    error,
                                    next.quality
                                );
                                ctx = *next;
                                download_dir = ctx.save_path.clone();
                                downloaded = 0;
                                stream_retries = 0;
                                saf_file_uri = None;
                                url.clear();
                                key.clear();
                                *controller.final_path.lock().await = None;
                                if !is_saf && file_opener.prepare_parent(&download_dir).is_err() {
                                    progress_sink.error(&ctx.task_id, "下载目录无法访问");
                                    break 'download;
                                }
                                continue 'download;
                            }
                            Ok(FallbackOutcome::Exhausted) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!(
                                        "{QUALITY_EXHAUSTED}，最后音质 {} 下载请求失败: {error}",
                                        ctx.quality
                                    ),
                                );
                                break 'download;
                            }
                            Err(fb_err) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!("切换音质失败: {fb_err}；原错误: {error}"),
                                );
                                break 'download;
                            }
                            Ok(FallbackOutcome::Disabled) => {}
                        }
                    }
                }
                log::error!("任务 {} 最终下载请求失败: {}", ctx.task_id, error);
                progress_sink.error(&ctx.task_id, &format!("下载请求失败: {}", error));
                break 'download;
            }
        };

        let mut early_fallback_reason: Option<(bool, String)> = None;
        let mut total = 0u64;
        match classify_http_response(&response, downloaded, ctx.file_size) {
            ResponseAction::RestartFromBeginning { total: t } => {
                // 部分 CDN 忽略 Range 并返回完整文件。不能将完整响应追加到已有片段，
                // 因此重新打开目标文件并从 0 开始写入。
                log::warn!("任务 {} 的服务器忽略续传范围，改为从头下载", ctx.task_id);
                file.take();
                downloaded = 0;
                let request = FileOpenRequest {
                    task_id: &ctx.task_id,
                    file_path: &download_dir,
                    is_saf,
                    saf_folder_uri: saf_folder_uri.as_deref(),
                    downloaded,
                };
                let Some(opened) = file_opener.open(request, progress_sink).await else {
                    break 'download;
                };
                downloaded = opened.downloaded;
                saf_file_uri = opened.saf_file_uri;
                file = Some(opened.writer);
                // SAF 插件可能重建了文件，删除任务时应使用最新的真实 URI。
                if is_saf {
                    *controller.final_path.lock().await = saf_file_uri.clone();
                }
                // 这个响应是完整文件，重新打开后仍需正常读取流和写入。
                total = t;
            }
            ResponseAction::InvalidRange => {
                progress_sink.error(&ctx.task_id, "续传响应范围不匹配，请重试");
                break 'download;
            }
            ResponseAction::AlreadyComplete => {
                // 416 沿用原有完成语义，先把缓冲区写入磁盘。
                if let Some(ref mut writer) = file {
                    if let Err(error) = writer.flush() {
                        log::error!("刷新文件缓冲区失败: {}", error);
                        progress_sink
                            .error(&ctx.task_id, &format!("刷新文件缓冲区失败: {}", error));
                        break 'download;
                    }
                }
                completed_ok = true;
                break 'download;
            }
            ResponseAction::LinkExpired => {
                if downloaded == 0 && quality_fallback.is_some() {
                    early_fallback_reason =
                        Some((true, format!("音源直链不可用 (HTTP {})", response.status().as_u16())));
                } else {
                    progress_sink.link_expired(&ctx.task_id, downloaded);
                    break 'download;
                }
            }
            ResponseAction::HttpError(status) => {
                if downloaded == 0 && quality_fallback.is_some() {
                    early_fallback_reason = Some((false, format!("服务器错误: HTTP {status}")));
                } else {
                    log::error!("任务 {} 服务器错误: {}", ctx.task_id, status);
                    progress_sink.error(&ctx.task_id, &format!("服务器错误: HTTP {}", status));
                    break 'download;
                }
            }
            ResponseAction::Stream { total: t } => {
                total = t;
            }
        }

        if early_fallback_reason.is_none() && downloaded == 0 {
            if let Err(content_err) = validate_audio_http_response(
                &response,
                is_expected_lossless_quality(&ctx.quality, &ctx.quality_filename),
                decrypt_ctx.enabled,
            ) {
                if quality_fallback.is_some() {
                    early_fallback_reason = Some((false, content_err));
                } else {
                    progress_sink.error(&ctx.task_id, &content_err);
                    break 'download;
                }
            }
        }

        if let Some((was_link_expired, reason)) = early_fallback_reason {
            drop(response);
            drop(file.take());
            if !is_saf
                && std::fs::metadata(&download_dir)
                    .map(|m| m.len() == 0)
                    .unwrap_or(false)
            {
                let _ = file_deleter.remove(&download_dir).await;
            }
            if let Some(fallback) = quality_fallback {
                let fb_res = tokio::select! {
                    biased;
                    _ = controller.cancel_token.cancelled() => break 'download,
                    result = fallback.next(&ctx, &config) => result,
                };
                match fb_res {
                    Ok(FallbackOutcome::Next(next)) => {
                        if !attempted.insert(next.quality.clone()) {
                            progress_sink.error(&ctx.task_id, "音质降级出现重复候选，已停止");
                            break 'download;
                        }
                        log::info!(
                            "任务 {} 音质 {} 直链响应异常 ({})，自动降级至 {}",
                            ctx.task_id,
                            ctx.quality,
                            reason,
                            next.quality
                        );
                        ctx = *next;
                        download_dir = ctx.save_path.clone();
                        downloaded = 0;
                        stream_retries = 0;
                        saf_file_uri = None;
                        url.clear();
                        key.clear();
                        *controller.final_path.lock().await = None;
                        if !is_saf && file_opener.prepare_parent(&download_dir).is_err() {
                            progress_sink.error(&ctx.task_id, "下载目录无法访问");
                            break 'download;
                        }
                        continue 'download;
                    }
                    Ok(FallbackOutcome::Exhausted) => {
                        progress_sink.error(
                            &ctx.task_id,
                            &format!(
                                "{QUALITY_EXHAUSTED}，最后音质 {} 失败: {reason}",
                                ctx.quality
                            ),
                        );
                        break 'download;
                    }
                    Err(fb_err) => {
                        progress_sink.error(
                            &ctx.task_id,
                            &format!("切换音质失败: {fb_err}；原错误: {reason}"),
                        );
                        break 'download;
                    }
                    Ok(FallbackOutcome::Disabled) => {}
                }
            }
            if was_link_expired {
                progress_sink.link_expired(&ctx.task_id, downloaded);
            } else {
                progress_sink.error(&ctx.task_id, &reason);
            }
            break 'download;
        }

        // 流读取、解密、写入和速度采样在共享核心中执行；writer 可以来自普通路径或 SAF。
        let Some(writer) = file.as_mut() else {
            progress_sink.error(&ctx.task_id, "下载文件句柄已失效");
            break 'download;
        };
        let outcome = write_response_stream(
            response,
            writer,
            &mut downloaded,
            &mut stream_retries,
            StreamWriteContext {
                total,
                decrypt_context: &decrypt_ctx,
                controller: &controller,
                progress_sink,
                task_id: &ctx.task_id,
            },
        )
        .await;
        match outcome {
            StreamOutcome::Completed => {
                log::info!("下载完成: {}", download_dir);
                completed_ok = true;
                break 'download;
            }
            StreamOutcome::Paused => {
                if controller.wait_for_resume_or_cancel().await {
                    break 'download;
                }
                // 恢复后重新获取链接；关闭旧句柄后，下次按当前偏移打开文件。
                url.clear();
                key.clear();
                file = None;
                continue 'download;
            }
            StreamOutcome::Retry => {
                // 断流后旧链接可能已过期，下一轮重新请求链接再续传。
                url.clear();
                key.clear();
                file = None;
                continue 'download;
            }
            StreamOutcome::Canceled | StreamOutcome::Failed => break 'download,
        }
    }

    // 显式关闭文件句柄，释放资源
    drop(file);

    // 下载成功后，根据设置决定是否写入 metadata（歌词/封面）
    if completed_ok {
        // 若自定义音源返回的实际音频容器魔数（如 .m4a / .mp3 / .ogg / .flac）与预设文件扩展名不一致，
        // 在写入标签前自动对齐真实扩展名，防止 lofty 按错误后缀解析失败以及飞牛扫库识别异常。
        if !is_saf {
            if let Some(actual_ext) = detect_audio_extension_from_magic(&download_dir) {
                let cur_ext = std::path::Path::new(&download_dir)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                if !cur_ext.eq_ignore_ascii_case(actual_ext) {
                    let base_target = std::path::Path::new(&download_dir)
                        .with_extension(actual_ext)
                        .to_string_lossy()
                        .into_owned();
                    let mut target_path = base_target.clone();
                    if std::path::Path::new(&target_path).exists() {
                        for num in 1..10_000 {
                            if let Ok(cand) =
                                crate::download::path::numbered_path(&base_target, num, false)
                            {
                                if !std::path::Path::new(&cand).exists() {
                                    target_path = cand;
                                    break;
                                }
                            }
                        }
                    }
                    if std::fs::rename(&download_dir, &target_path).is_ok() {
                        log::info!(
                            "任务 {} 检测到实际音频容器为 .{}，已自动修正文件扩展名: {} -> {}",
                            ctx.task_id,
                            actual_ext,
                            download_dir,
                            target_path
                        );
                        download_dir = target_path;
                        *controller.final_path.lock().await = Some(download_dir.clone());
                    }
                }
            }
        }

        // 文件传输结束，先通知 Rust 任务状态进入 processing，再执行收尾处理。
        progress_sink.file_complete(&ctx.task_id);

        // 只有资源获取、标签和附属文件均完成后才发布成功。
        let postprocess_request = PostprocessRequest {
            context: &ctx,
            audio_path: &download_dir,
            is_saf,
            saf_file_uri: saf_file_uri.as_deref(),
            saf_folder_uri: saf_folder_uri.as_deref(),
            config: &config,
        };
        let result = tokio::select! {
            biased;
            _ = controller.cancel_token.cancelled() => None,
            result = postprocessor.process(postprocess_request, progress_sink) => Some(result),
        };
        match result {
            Some(Ok(paths)) => *controller.sidecar_final_paths.lock().await = paths,
            Some(Err(error)) => {
                progress_sink.metadata_error(&ctx.task_id, &error);
                progress_sink.error(
                    &ctx.task_id,
                    &format!("{}: {error}", super::postprocess::POSTPROCESS_FAILED),
                );
                completed_ok = false;
            }
            None => completed_ok = false,
        }

        // 全部处理完成，发送下载完成事件
        let final_display_path = if is_saf {
            saf_file_uri.clone().unwrap_or_else(|| download_dir.clone())
        } else {
            download_dir.clone()
        };
        if completed_ok {
            progress_sink.completed(&ctx.task_id, &final_display_path, saf_folder_uri.clone());
        }
    }

    // 如果任务被取消且用户要求删除文件，通过平台文件接口清理普通路径或 SAF URI。
    if controller.cancel_token.is_cancelled()
        && controller.delete_file_on_cancel.load(Ordering::SeqCst)
    {
        let path_to_delete = if is_saf {
            saf_file_uri.as_deref()
        } else {
            Some(download_dir.as_str())
        };
        if let Some(path) = path_to_delete {
            if let Err(error) = file_deleter.remove(path).await {
                log::error!("删除文件失败: {}", error);
            } else {
                log::info!("文件已成功删除: {}", path);
            }
        } else {
            // SAF 文件可能尚未创建；此时没有有效 URI，也就没有可删除的文件。
            log::warn!("任务 {} 取消时未记录 SAF 文件 URI，无法删除", ctx.task_id);
        }
    }

    completed_ok
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use futures_util::future::BoxFuture;
    use tokio::sync::{Mutex, Notify};
    use tokio_util::sync::CancellationToken;

    use super::download_task;
    use crate::adapters::local::download_file::LocalDownloadFileOpener;
    use crate::adapters::local::file_deleter::LocalFileDeleter;
    use crate::download::config::DownloadConfig;
    use crate::download::context::{SongInfo, TaskContext};
    use crate::download::engine::TaskController;
    use crate::download::link::DownloadLinkProvider;
    use crate::download::ports::{
        DownloadProgressSink, DownloadWorkerPorts, NoopDownloadPostprocessor, PostprocessRequest,
    };
    use crate::platforms::Platform;

    struct RejectedLink;

    impl DownloadLinkProvider for RejectedLink {
        fn fetch<'a>(
            &'a self,
            _platform: Platform,
            _song_mid: &'a str,
            _filename: &'a str,
        ) -> BoxFuture<'a, Result<(String, String), String>> {
            Box::pin(async { Err("平台拒绝".to_string()) })
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        errors: StdMutex<Vec<String>>,
        file_completions: AtomicUsize,
        completions: AtomicUsize,
    }

    impl DownloadProgressSink for RecordingSink {
        fn progress(&self, _task_id: &str, _downloaded: u64, _total: u64, _speed: u64) {}
        fn file_complete(&self, _task_id: &str) {
            self.file_completions.fetch_add(1, Ordering::Relaxed);
        }
        fn completed(&self, _task_id: &str, _final_path: &str, _saf_folder_uri: Option<String>) {
            self.completions.fetch_add(1, Ordering::Relaxed);
        }
        fn error(&self, _task_id: &str, message: &str) {
            self.errors.lock().unwrap().push(message.to_string());
        }
        fn link_expired(&self, _task_id: &str, _current_offset: u64) {}
        fn metadata_error(&self, _task_id: &str, _message: &str) {}
    }

    #[tokio::test]
    async fn worker_reports_link_rejection_without_tauri() {
        let file_path = std::env::temp_dir().join("hotdownloader-worker-test.mp3");
        let context = TaskContext {
            task_id: "test-task".into(),
            platform: Platform::QqMusic,
            song_mid: "song-mid".into(),
            song_id: 1,
            url: String::new(),
            save_path: file_path.to_string_lossy().to_string(),
            quality: "320kmp3".into(),
            key: String::new(),
            file_size: 100,
            downloaded_offset: 0,
            song_info: SongInfo {
                title: "歌曲".into(),
                artist: "歌手".into(),
                album: String::new(),
                quality: "320kmp3".into(),
                cover_url: String::new(),
            },
            quality_filename: "song.mp3".into(),
            final_path: Arc::new(Mutex::new(None)),
        };
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            url_ready: Arc::new(Notify::new()),
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: Arc::new(Mutex::new(None)),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(true)),
            done: Arc::new(Notify::new()),
        };
        let config = DownloadConfig {
            download_dir: std::env::temp_dir().to_string_lossy().to_string(),
            naming_template: "{song} - {artist}".into(),
            saf_folder_uri: None,
            write_metadata: false,
            cover_quality: Default::default(),
            download_lrc: false,
            download_lrc_format: Default::default(),
            download_lrc_translation: false,
            lyric_romanization: false,
            download_cover: false,
        };
        let sink = RecordingSink::default();

        // 文件和链接端口均使用与 Tauri 无关的实现，验证核心能独立执行失败状态流转。
        let completed = download_task(
            context,
            controller,
            config,
            DownloadWorkerPorts {
                quality_fallback: None,
                link_provider: &RejectedLink,
                progress_sink: &sink,
                file_opener: &LocalDownloadFileOpener,
                file_deleter: &LocalFileDeleter,
                postprocessor: &NoopDownloadPostprocessor,
            },
        )
        .await;
        assert!(!completed);
        assert_eq!(
            sink.errors.lock().unwrap().as_slice(),
            ["获取下载链接失败: 平台拒绝"]
        );
    }

    struct LocalLink(String);
    impl DownloadLinkProvider for LocalLink {
        fn fetch<'a>(
            &'a self,
            _: Platform,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(String, String), String>> {
            Box::pin(async { Ok((self.0.clone(), String::new())) })
        }
    }

    struct ReadOnlyFile {
        capacity: usize,
    }
    impl crate::download::ports::DownloadFileOpener for ReadOnlyFile {
        fn prepare_parent(&self, _: &str) -> std::io::Result<()> {
            Ok(())
        }
        fn open<'a>(
            &'a self,
            request: crate::download::ports::FileOpenRequest<'a>,
            _: &'a dyn DownloadProgressSink,
        ) -> BoxFuture<'a, Option<crate::download::ports::OpenedDownloadFile>> {
            Box::pin(async move {
                Some(crate::download::ports::OpenedDownloadFile {
                    writer: std::io::BufWriter::with_capacity(
                        self.capacity,
                        std::fs::File::open(request.file_path).unwrap(),
                    ),
                    downloaded: 0,
                    saf_file_uri: None,
                })
            })
        }
    }

    struct FailedPostprocessor;
    impl crate::download::ports::DownloadPostprocessor for FailedPostprocessor {
        fn process<'a>(
            &'a self,
            _: PostprocessRequest<'a>,
            _: &'a dyn DownloadProgressSink,
        ) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async { Err("封面请求失败: HTTP 503".into()) })
        }
    }

    async fn assert_worker_failure(capacity: Option<usize>, expected: &str) {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir().join(format!(
            "hotdownloader-readonly-{:x}.mp3",
            rand::random::<u64>()
        ));
        std::fs::write(&path, b"original sentinel").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/synthetic.mp3", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("local HTTP accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut bytes = [0u8; 1024];
                let count = stream.read(&mut bytes).unwrap();
                assert!(count > 0 && request.len() < 16 * 1024);
                request.extend_from_slice(&bytes[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest")
                .unwrap();
        });
        let context = TaskContext {
            task_id: "write-failure".into(),
            platform: Platform::QqMusic,
            song_mid: "syntheticMid".into(),
            song_id: 1,
            url: String::new(),
            save_path: path.to_string_lossy().into(),
            quality: "320kmp3".into(),
            key: String::new(),
            file_size: 4,
            downloaded_offset: 0,
            song_info: SongInfo {
                title: "Synthetic".into(),
                artist: "Fixture".into(),
                album: String::new(),
                quality: "320kmp3".into(),
                cover_url: String::new(),
            },
            quality_filename: "synthetic.mp3".into(),
            final_path: Arc::new(Mutex::new(None)),
        };
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            url_ready: Arc::new(Notify::new()),
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: Arc::new(Mutex::new(None)),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(true)),
            done: Arc::new(Notify::new()),
        };
        let sink = RecordingSink::default();
        let readonly = ReadOnlyFile {
            capacity: capacity.unwrap_or(1),
        };
        let completed = tokio::time::timeout(
            Duration::from_secs(5),
            download_task(
                context,
                controller,
                DownloadConfig {
                    download_dir: std::env::temp_dir().to_string_lossy().into(),
                    naming_template: "{song}".into(),
                    saf_folder_uri: None,
                    write_metadata: false,
                    cover_quality: Default::default(),
                    download_lrc: false,
                    download_lrc_format: Default::default(),
                    download_lrc_translation: false,
                    lyric_romanization: false,
                    download_cover: false,
                },
                DownloadWorkerPorts {
                    quality_fallback: None,
                    link_provider: &LocalLink(url),
                    progress_sink: &sink,
                    file_opener: if capacity.is_some() {
                        &readonly
                    } else {
                        &LocalDownloadFileOpener
                    },
                    file_deleter: &LocalFileDeleter,
                    postprocessor: &FailedPostprocessor,
                },
            ),
        )
        .await
        .unwrap();
        server.join().unwrap();
        let contents = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!completed);
        assert_eq!(
            contents,
            if capacity.is_some() {
                b"original sentinel".as_slice()
            } else {
                b"test".as_slice()
            }
        );
        assert_eq!(
            sink.file_completions.load(Ordering::Relaxed),
            usize::from(capacity.is_none())
        );
        assert_eq!(sink.completions.load(Ordering::Relaxed), 0);
        let errors = sink.errors.lock().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].starts_with(expected),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[tokio::test]
    async fn worker_does_not_complete_after_os_write_failure() {
        assert_worker_failure(Some(1), "写入文件失败").await;
    }

    #[tokio::test]
    async fn worker_does_not_complete_after_buffer_flush_failure() {
        assert_worker_failure(Some(1024), "刷新文件缓冲区失败").await;
    }

    #[tokio::test]
    async fn worker_keeps_audio_and_reports_error_when_postprocess_fails() {
        assert_worker_failure(None, super::super::postprocess::POSTPROCESS_FAILED).await;
    }
}
