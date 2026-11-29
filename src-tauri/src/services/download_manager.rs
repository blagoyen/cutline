use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify};

use crate::error::CommandError;
use crate::models::download::{DownloadRequest, DownloadSection, DownloadStatus, DownloadTask};
use crate::models::Settings;
use crate::services::binaries::{self, Tool};
use crate::services::{ffmpeg, process_manager, yt_dlp};
use crate::util::{lock, now_ms, sanitize_filename, section_timestamp, unique_path};

/// Machine readable progress line forced through `--progress-template`.
const PROGRESS_TEMPLATE: &str = "download:YTCUT_PROGRESS|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s";
const PROGRESS_PREFIX: &str = "YTCUT_PROGRESS|";

pub struct DownloadManager {
    app: AppHandle,
    settings: Arc<Mutex<Settings>>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    tasks: Vec<DownloadTask>,
    controls: HashMap<String, TaskControl>,
}

#[derive(Clone)]
struct TaskControl {
    cancel: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    pid: Arc<Mutex<Option<u32>>>,
}

impl TaskControl {
    fn new() -> Self {
        Self {
            cancel: Arc::new(Notify::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
            pid: Arc::new(Mutex::new(None)),
        }
    }
}

struct Outcome {
    path: PathBuf,
    size: u64,
    duration_ms: Option<u64>,
    has_audio: bool,
    has_video: bool,
}

struct ChildLine {
    text: String,
    from_stdout: bool,
}

struct Progress {
    downloaded: Option<u64>,
    total: Option<u64>,
    estimate: Option<u64>,
    speed: Option<f64>,
    eta: Option<u64>,
    ratio: Option<f32>,
}

impl Progress {
    fn empty() -> Self {
        Self {
            downloaded: None,
            total: None,
            estimate: None,
            speed: None,
            eta: None,
            ratio: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_progress_lines() {
        let line = "YTCUT_PROGRESS|downloading|5242880|12582912|NA|3456789.12|2";
        let parsed = parse_progress(line).unwrap();
        assert_eq!(parsed.downloaded, Some(5_242_880));
        assert_eq!(parsed.total, Some(12_582_912));
        assert_eq!(parsed.speed, Some(3_456_789.12));
        assert_eq!(parsed.eta, Some(2));
        assert_eq!(parsed.estimate, None);

        let finished = "YTCUT_PROGRESS|finished|5658392|5658392|NA|1181308.81|NA";
        let parsed = parse_progress(finished).unwrap();
        assert_eq!(parsed.downloaded, Some(5_658_392));
        assert_eq!(parsed.eta, None);
    }

    #[test]
    fn ignores_unrelated_and_malformed_lines() {
        assert!(parse_progress("[download] 42% of 10MiB").is_none());
        assert!(parse_progress("YTCUT_PROGRESS|downloading|NA|NA|NA|NA|NA").is_some());
        assert!(parse_progress("YTCUT_PROGRESS|only|two").is_none());
    }
}

fn number(raw: &str) -> Option<f64> {
    if raw == "NA" || raw.is_empty() {
        return None;
    }
    raw.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

fn parse_progress(line: &str) -> Option<Progress> {
    let rest = line.strip_prefix(PROGRESS_PREFIX)?;
    // status|downloaded|total|estimate|speed|eta — parsed without allocating.
    let mut parts = rest.split('|').skip(1);
    let downloaded = number(parts.next()?).map(|v| v as u64);
    let total = number(parts.next()?).map(|v| v as u64);
    let estimate = number(parts.next()?).map(|v| v as u64);
    let speed = number(parts.next()?);
    let eta = number(parts.next()?).map(|v| v as u64);
    let denom = total.or(estimate);
    let ratio = match (downloaded, denom) {
        (Some(d), Some(t)) if t > 0 => Some((d as f32 / t as f32).clamp(0.0, 1.0)),
        _ => None,
    };
    Some(Progress {
        downloaded,
        total,
        estimate,
        speed,
        eta,
        ratio,
    })
}

fn parse_hms_ms(raw: &str) -> Option<u64> {
    let mut parts = raw.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    if !h.is_finite() || !m.is_finite() || !s.is_finite() || h < 0.0 || m < 0.0 || s < 0.0 {
        return None;
    }
    Some(((h * 3600.0 + m * 60.0 + s) * 1000.0).round() as u64)
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let val: f64 = trimmed[..idx].parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let unit = trimmed[idx..].trim().to_ascii_lowercase();
    let mult = match unit.as_str() {
        "kib" | "kb" | "k" => 1024.0,
        "mib" | "mb" | "m" => 1024.0 * 1024.0,
        "gib" | "gb" | "g" => 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    Some((val * mult).round() as u64)
}

/// Parse live FFmpeg progress lines (`frame=... size=4096kB time=00:00:12.48 bitrate=2689kbits/s speed=3.8x`)
/// emitted on stderr while `yt-dlp --download-sections` trims a clip.
fn parse_ffmpeg_progress(line: &str, section_duration_ms: u64) -> Option<Progress> {
    if section_duration_ms == 0 || !line.contains("time=") {
        return None;
    }
    let time_pos = line.find("time=")?;
    let time_token = line[time_pos + 5..].split_whitespace().next()?;
    let cur_ms = parse_hms_ms(time_token)?;
    let ratio = (cur_ms as f32 / section_duration_ms as f32).clamp(0.01, 0.99);

    let downloaded = line
        .find("size=")
        .and_then(|pos| line[pos + 5..].trim_start().split_whitespace().next())
        .and_then(parse_size_bytes);

    let speed_x = line
        .find("speed=")
        .and_then(|pos| line[pos + 6..].trim_start().split_whitespace().next())
        .and_then(|tok| tok.trim_end_matches('x').parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.01);

    let bitrate_bps = line
        .find("bitrate=")
        .and_then(|pos| line[pos + 8..].trim_start().split_whitespace().next())
        .and_then(|tok| tok.trim_end_matches("kbits/s").parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|kbps| kbps * 125.0);

    let speed = match (bitrate_bps, speed_x) {
        (Some(bps), Some(sx)) => Some(bps * sx),
        (Some(bps), None) => Some(bps),
        _ => None,
    };

    let eta = speed_x.map(|sx| {
        let rem_secs = section_duration_ms.saturating_sub(cur_ms) as f64 / 1000.0;
        (rem_secs / sx).ceil() as u64
    });

    let estimate = downloaded.and_then(|d| {
        if ratio > 0.02 {
            Some((d as f64 / ratio as f64).round() as u64)
        } else {
            None
        }
    });

    Some(Progress {
        downloaded,
        total: None,
        estimate,
        speed,
        eta,
        ratio: Some(ratio),
    })
}

fn stage_marker(line: &str) -> bool {
    line.contains("[Merger]")
        || line.contains("[ExtractAudio]")
        || line.contains("[VideoRemuxer]")
        || line.contains("[VideoConvertor]")
        || line.contains("[FixupM4a]")
        || line.contains("[Metadata]")
        || line.contains("[EmbedThumbnail]")
}

/// Build yt-dlp args for one section. Sections are downloaded separately and joined with ffmpeg.
fn build_args(
    task: &DownloadTask,
    section: &DownloadSection,
    tmp_dir: &Path,
    ffmpeg_dir: Option<&Path>,
    settings: &Settings,
) -> Vec<String> {
    let is_tiktok_sound = crate::services::tiktok::is_tiktok_sound_url(&task.url);
    let mut args: Vec<String> = vec![
        "--ignore-config".into(),
        "--no-warnings".into(),
        "--no-mtime".into(),
        "--newline".into(),
        "--progress".into(),
        "--concurrent-fragments".into(),
        "4".into(),
        "--retries".into(),
        "10".into(),
        "--fragment-retries".into(),
        "10".into(),
        "--extractor-retries".into(),
        // Avoid retry loops on auth errors.
        if settings.auth_enabled { "0".into() } else { "3".into() },
        "--socket-timeout".into(),
        "20".into(),
    ];

    if !task.full_video {
        args.push("--download-sections".into());
        args.push(format!(
            "*{}-{}",
            section_timestamp(section.start_ms),
            section_timestamp(section.end_ms)
        ));
    }

    if is_tiktok_sound {
        args.push("--playlist-items".into());
        args.push("1".into());
    } else {
        args.push("--no-playlist".into());
    }

    args.extend([
        "--progress-template".into(),
        PROGRESS_TEMPLATE.into(),
        "-o".into(),
        tmp_dir
            .join("clip.%(ext)s")
            .to_string_lossy()
            .into_owned(),
    ]);

    if let Some(dir) = ffmpeg_dir {
        args.push("--ffmpeg-location".into());
        args.push(dir.to_string_lossy().into_owned());
    }

    // Add source-appropriate yt-dlp args (cookies for YouTube & Twitch; JS runtime/PO Token for YouTube).
    yt_dlp::auth_args_for_url(settings, &task.url, &mut args);

    if task.format == "mp3" || is_tiktok_sound {
        args.extend([
            "-f".into(),
            "ba/b".into(),
            "-x".into(),
            "--audio-format".into(),
            "mp3".into(),
            "--audio-quality".into(),
            "0".into(),
        ]);
    } else {
        args.push("-f".into());
        args.push(yt_dlp::format_selector(&task.quality));
        args.push("--merge-output-format".into());
        args.push("mp4".into());
        if task.precise {
            args.push("--force-keyframes-at-cuts".into());
        }
    }

    args.push("--".into());
    args.push(task.url.clone());
    args
}

/// Join sections with ffmpeg's concat demuxer (stream copy).
async fn concat_sections(
    ffmpeg_bin: &Path,
    parts: &[PathBuf],
    destination: &Path,
) -> Result<(), CommandError> {
    if parts.len() < 2 {
        return Ok(());
    }

    let list_path = destination.with_extension("concat.txt");
    let mut list = String::new();
    for part in parts {
        // ffmpeg's concat demuxer expects single-quoted paths with internal quotes escaped.
        let escaped = part
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "'\\''");
        list.push_str("file '");
        list.push_str(&escaped);
        list.push_str("'\n");
    }
    tokio::fs::write(&list_path, list)
        .await
        .map_err(|err| CommandError::new("CONCAT_LIST_ERROR", err.to_string()))?;

    let args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        destination.to_string_lossy().into_owned(),
    ];

    let output = process_manager::run_capture(ffmpeg_bin, &args, Duration::from_secs(180)).await;
    // Remove the list file on every path, including spawn failures.
    let _ = tokio::fs::remove_file(&list_path).await;
    let output = output.map_err(|err| {
        CommandError::new("CONCAT_FAILED", "Could not merge the cuts into one file.")
            .with_detail(err.to_string())
    })?;

    if !output.success {
        return Err(
            CommandError::new(
                "CONCAT_FAILED",
                "Could not merge the cuts into one file. The selected ranges may have incompatible streams.",
            )
            .with_detail(output.stderr),
        );
    }
    Ok(())
}

/// Read child stdout/stderr splitting on BOTH `\n` and `\r` so FFmpeg's live
/// carriage-return progress updates arrive immediately instead of buffering until exit.
async fn read_lines<R>(mut reader: R, tx: mpsc::Sender<ChildLine>, from_stdout: bool)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut chunk = [0u8; 4096];
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if !buf.is_empty() {
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let _ = tx.send(ChildLine { text, from_stdout }).await;
                }
                break;
            }
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !buf.is_empty() {
                            let text = String::from_utf8_lossy(&buf).into_owned();
                            buf.clear();
                            if tx.send(ChildLine { text, from_stdout }).await.is_err() {
                                return;
                            }
                        }
                    } else if buf.len() < 4096 {
                        buf.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
}

async fn find_output(dir: &Path, format: &str) -> Option<PathBuf> {
    let preferred = if format == "mp3" { "mp3" } else { "mp4" };
    let mut best: Option<(u64, PathBuf)> = None;
    let mut fallback: Option<(u64, PathBuf)> = None;

    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
            continue;
        };
        if file_name.contains(".part") || file_name.ends_with(".ytdl") {
            continue;
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let size = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
        if ext == preferred {
            if best.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                best = Some((size, path));
            }
        } else if matches!(ext.as_str(), "mp4" | "mp3" | "mkv" | "webm" | "m4a") {
            if fallback.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                fallback = Some((size, path));
            }
        }
    }

    Some(best.or(fallback)?.1)
}

async fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if tokio::fs::rename(from, to).await.is_ok() {
        return Ok(());
    }
    tokio::fs::copy(from, to).await?;
    let _ = tokio::fs::remove_file(from).await;
    Ok(())
}

impl DownloadManager {
    pub fn new(app: AppHandle, settings: Arc<Mutex<Settings>>) -> Arc<Self> {
        Arc::new(Self {
            app,
            settings,
            inner: Mutex::new(Inner::default()),
        })
    }

    pub fn list(&self) -> Vec<DownloadTask> {
        lock(&self.inner).tasks.clone()
    }

    pub fn enqueue(&self, request: &DownloadRequest) -> Result<DownloadTask, CommandError> {
        let (canonical_url, _) = yt_dlp::canonicalize(&request.url)?;
        let sections = request.effective_sections();
        for section in &sections {
            if section.end_ms <= section.start_ms {
                return Err(CommandError::new(
                    "INVALID_RANGE",
                    "Each cut's end time must be after its start time.",
                ));
            }
            if section.end_ms - section.start_ms < 100 {
                return Err(CommandError::new(
                    "RANGE_TOO_SHORT",
                    "Select at least 0.1 seconds for each cut.",
                ));
            }
        }

        let mut normalised = request.clone();
        normalised.sections = sections;
        normalised.url = canonical_url;
        let task = DownloadTask::queued(&normalised);
        {
            let mut inner = lock(&self.inner);
            if inner.tasks.len() >= 200 {
                inner
                    .tasks
                    .retain(|t| !matches!(t.status, DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled));
            }
            inner.tasks.push(task.clone());
        }
        self.emit_snapshot(task.clone());
        Ok(task)
    }

    /// Start queued downloads up to the concurrency limit.
    pub fn pump(self: &Arc<Self>) {
        loop {
            let max = lock(&self.settings).max_concurrent_downloads.max(1) as usize;

            let next = {
                let mut inner = lock(&self.inner);
                let running = inner
                    .tasks
                    .iter()
                    .filter(|t| t.status.is_active())
                    .count();
                if running >= max {
                    break;
                }
                let Some(task) = inner
                    .tasks
                    .iter_mut()
                    .find(|t| t.status == DownloadStatus::Queued)
                else {
                    break;
                };
                task.status = DownloadStatus::Fetching;
                task.started_at = Some(now_ms());
                task.attempt += 1;
                task.error = None;
                task.error_code = None;
                task.error_detail = None;
                let snapshot = task.clone();
                let id = snapshot.id.clone();
                inner.controls.insert(id.clone(), TaskControl::new());
                Some((id, snapshot))
            };

            let Some((id, snapshot)) = next else { break };
            self.emit_snapshot(snapshot);

            let this = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                this.run(id).await;
            });
        }
    }

    async fn run(self: Arc<Self>, id: String) {
        let (task, control) = {
            let inner = lock(&self.inner);
            (
                inner.tasks.iter().find(|t| t.id == id).cloned(),
                inner.controls.get(&id).cloned(),
            )
        };
        let (Some(task), Some(control)) = (task, control) else {
            return;
        };

        #[cfg(target_os = "ios")]
        let result = self.execute_ios(&task, &control).await;
        #[cfg(not(target_os = "ios"))]
        let result = self.execute(&task, &control).await;
        let was_cancelled = control.cancelled.load(Ordering::SeqCst);

        let snapshot = {
            let mut inner = lock(&self.inner);
            let snapshot = if let Some(entry) = inner.tasks.iter_mut().find(|t| t.id == id) {
                match result {
                    Ok(outcome) => {
                        entry.status = DownloadStatus::Completed;
                        entry.progress = 1.0;
                        entry.output_path = Some(outcome.path.to_string_lossy().into_owned());
                        entry.file_size = Some(outcome.size);
                        entry.duration_ms = outcome.duration_ms;
                        entry.has_audio = outcome.has_audio;
                        entry.has_video = outcome.has_video;
                        entry.speed_bps = None;
                        entry.eta_secs = None;
                        entry.error = None;
                        entry.error_code = None;
                        entry.error_detail = None;
                    }
                    Err(err) => {
                        if was_cancelled {
                            entry.status = DownloadStatus::Cancelled;
                        } else {
                            entry.status = DownloadStatus::Failed;
                            entry.error = Some(err.message.clone());
                            entry.error_code = Some(err.code.clone());
                            entry.error_detail = err.detail.clone();
                        }
                        entry.speed_bps = None;
                        entry.eta_secs = None;
                    }
                }
                entry.finished_at = Some(now_ms());
                Some(entry.clone())
            } else {
                None
            };
            inner.controls.remove(&id);
            snapshot
        };

        if let Some(snapshot) = snapshot {
            self.emit_snapshot(snapshot);
        }
        self.pump();
    }

    /// Download a TikTok `/music/...` sound directly from its master `playUrl` using FFmpeg
    /// so we get the clean audio track (not a playlist of videos) with live progress.
    #[allow(clippy::too_many_arguments)]
    async fn run_tiktok_sound_section(
        &self,
        task: &DownloadTask,
        control: &TaskControl,
        settings: &Settings,
        section: &DownloadSection,
        section_index: usize,
        total_sections: usize,
        section_dir: &Path,
        tmp_root: &Path,
        tmp_dir: &Path,
    ) -> Result<Option<PathBuf>, CommandError> {
        let sound = crate::services::tiktok::resolve_sound(&task.url).await?;
        let ffmpeg_bin = binaries::resolve(Tool::Ffmpeg, settings).ok_or_else(|| {
            CommandError::new(
                "FFMPEG_MISSING",
                "FFmpeg is required to download TikTok sounds. Install it in Settings.",
            )
        })?;

        let out_path = section_dir.join("clip.mp3");
        let headers = format!(
            "Referer: {}\r\nUser-Agent: {}\r\n",
            crate::services::tiktok::TIKTOK_REFERER,
            crate::services::tiktok::TIKTOK_USER_AGENT
        );

        let mut args: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-headers".into(),
            headers,
        ];
        if !task.full_video {
            args.push("-ss".into());
            args.push(section_timestamp(section.start_ms));
            args.push("-to".into());
            args.push(section_timestamp(section.end_ms));
        }
        args.extend([
            "-i".into(),
            sound.play_url,
            "-vn".into(),
            "-codec:a".into(),
            "libmp3lame".into(),
            "-q:a".into(),
            "0".into(),
            "-metadata".into(),
            format!("title={}", sound.title),
        ]);
        if let Some(author) = sound.author {
            args.push("-metadata".into());
            args.push(format!("artist={author}"));
        }
        args.push(out_path.to_string_lossy().into_owned());

        let mut command = Command::new(&ffmpeg_bin);
        command
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        process_manager::hide_console(&mut command);

        let mut child = command.spawn().map_err(|err| {
            CommandError::new("PROCESS_SPAWN_FAILED", "Could not start FFmpeg.")
                .with_detail(err.to_string())
        })?;
        let pid = child.id();
        let stderr = child.stderr.take();
        let (tx, mut rx) = mpsc::channel::<ChildLine>(128);
        if let Some(reader) = stderr {
            tauri::async_runtime::spawn(read_lines(reader, tx, false));
        }

        let section_duration_ms = section.end_ms.saturating_sub(section.start_ms);
        let mut stderr_lines: Vec<String> = Vec::new();
        let mut last_emit = std::time::Instant::now() - Duration::from_secs(1);
        let mut ticker = tokio::time::interval(Duration::from_millis(200));

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if control.cancelled.load(Ordering::SeqCst) {
                        if let Some(id) = pid {
                            process_manager::kill_tree(id);
                        }
                        let _ = child.kill().await;
                        let _ = tokio::fs::remove_dir_all(tmp_dir).await;
                        let _ = tokio::fs::remove_dir_all(tmp_root).await;
                        return Err(CommandError::new("CANCELLED", "Download cancelled."));
                    }
                }
                maybe_line = rx.recv() => {
                    let Some(line) = maybe_line else { break };
                    if stderr_lines.len() >= 120 {
                        stderr_lines.remove(0);
                    }
                    stderr_lines.push(line.text.clone());
                    if let Some(progress) = parse_ffmpeg_progress(&line.text, section_duration_ms) {
                        if last_emit.elapsed() >= Duration::from_millis(200) {
                            self.apply_progress_scaled(
                                &task.id,
                                &progress,
                                DownloadStatus::Fetching,
                                section_index,
                                total_sections,
                            );
                            last_emit = std::time::Instant::now();
                        }
                    }
                }
            }
        }

        let status = child.wait().await.map_err(|err| {
            CommandError::new("PROCESS_WAIT_FAILED", "FFmpeg exited unexpectedly.")
                .with_detail(err.to_string())
        })?;

        if control.cancelled.load(Ordering::SeqCst) {
            return Err(CommandError::new("CANCELLED", "Download cancelled."));
        }
        if status.success() && tokio::fs::metadata(&out_path).await.map(|m| m.len() > 0).unwrap_or(false) {
            return Ok(Some(out_path));
        }
        Err(CommandError::new(
            "TIKTOK_SOUND_DOWNLOAD_FAILED",
            "FFmpeg could not extract the TikTok sound audio.",
        )
        .with_detail(stderr_lines.join("\n")))
    }

/// Download one section and return the output file.
    #[allow(clippy::too_many_arguments)]
    async fn run_section(
        &self,
        task: &DownloadTask,
        control: &TaskControl,
        settings: &Settings,
        section: &DownloadSection,
        section_index: usize,
        total_sections: usize,
        section_dir: &Path,
        tmp_root: &Path,
        tmp_dir: &Path,
        yt_dlp_bin: &Path,
        ffmpeg_dir: Option<&Path>,
    ) -> Result<PathBuf, CommandError> {
        if crate::services::tiktok::is_tiktok_sound_url(&task.url) {
            if let Some(path) = self
                .run_tiktok_sound_section(
                    task,
                    control,
                    settings,
                    section,
                    section_index,
                    total_sections,
                    section_dir,
                    tmp_root,
                    tmp_dir,
                )
                .await?
            {
                return Ok(path);
            }
        }

        let args = build_args(task, section, section_dir, ffmpeg_dir, settings);

        let mut command = Command::new(yt_dlp_bin);
        command
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        process_manager::hide_console(&mut command);

        let mut child = command.spawn().map_err(|err| {
            CommandError::new("PROCESS_SPAWN_FAILED", "Could not start yt-dlp.")
                .with_detail(err.to_string())
        })?;

        *lock(&control.pid) = child.id();

        let (tx, mut rx) = mpsc::channel::<ChildLine>(256);
        if let Some(stdout) = child.stdout.take() {
            tauri::async_runtime::spawn(read_lines(stdout, tx.clone(), true));
        }
        if let Some(stderr) = child.stderr.take() {
            tauri::async_runtime::spawn(read_lines(stderr, tx.clone(), false));
        }
        drop(tx);

        let section_duration_ms = section.end_ms.saturating_sub(section.start_ms);
        let mut progress: Option<Progress> = None;
        // Set when a new progress line arrives; the ticker only emits fresh data.
        let mut progress_dirty = false;
        let mut stage = DownloadStatus::Fetching;
        let mut stderr_tail: VecDeque<String> = VecDeque::new();
        let mut cancelled = false;
        let mut ticker = tokio::time::interval(Duration::from_millis(200));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = control.cancel.notified() => {
                    cancelled = true;
                    break;
                }
                _ = ticker.tick() => {
                    if control.cancelled.load(Ordering::SeqCst) {
                        cancelled = true;
                        break;
                    }
                    if progress_dirty {
                        if let Some(current) = &progress {
                            self.apply_progress_scaled(&task.id, current, stage, section_index, total_sections);
                        }
                        progress_dirty = false;
                    }
                }
                incoming = rx.recv() => {
                    match incoming {
                        None => break,
                        Some(line) => {
                            if line.from_stdout && line.text.starts_with(PROGRESS_PREFIX) {
                                if let Some(parsed) = parse_progress(&line.text) {
                                    progress = Some(parsed);
                                    progress_dirty = true;
                                }
                                continue;
                            }
                            if let Some(ff) = parse_ffmpeg_progress(&line.text, section_duration_ms) {
                                progress = Some(ff);
                                progress_dirty = true;
                                continue;
                            }
                            if stage == DownloadStatus::Fetching && stage_marker(&line.text) {
                                stage = DownloadStatus::Processing;
                                self.apply_progress_scaled(
                                    &task.id,
                                    progress.as_ref().unwrap_or(&Progress::empty()),
                                    stage,
                                    section_index,
                                    total_sections,
                                );
                            }
                            if !line.from_stdout {
                                let trimmed = line.text.trim();
                                if !trimmed.is_empty() {
                                    if stderr_tail.len() >= 80 {
                                        stderr_tail.pop_front();
                                    }
                                    stderr_tail.push_back(trimmed.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        if cancelled {
            if let Some(pid) = *lock(&control.pid) {
                process_manager::kill_tree(pid);
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            cleanup_tmp_root(&tmp_root).await;
            return Err(CommandError::new("CANCELLED", "Download cancelled."));
        }

        let status = match tokio::time::timeout(Duration::from_secs(120), child.wait()).await {
            Ok(result) => result.map_err(|err| {
                CommandError::new("PROCESS_FAILED", "yt-dlp stopped unexpectedly.")
                    .with_detail(err.to_string())
            })?,
            Err(_) => {
                if let Some(pid) = *lock(&control.pid) {
                    process_manager::kill_tree(pid);
                }
                let _ = child.start_kill();
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                cleanup_tmp_root(&tmp_root).await;
                return Err(CommandError::new(
                    "PROCESS_TIMEOUT",
                    "The download stalled and was stopped. Try again.",
                ));
            }
        };

        if control.cancelled.load(Ordering::SeqCst) {
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            cleanup_tmp_root(&tmp_root).await;
            return Err(CommandError::new("CANCELLED", "Download cancelled."));
        }

        if !status.success() {
            let stderr = stderr_tail
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            cleanup_tmp_root(&tmp_root).await;
            return Err(yt_dlp::map_error_for_settings(
                &stderr,
                "yt-dlp could not download this clip. The video may restrict downloads or the selected range may be unavailable.",
                settings,
            ));
        }

        self.apply_progress_scaled(
            &task.id,
            progress.as_ref().unwrap_or(&Progress::empty()),
            DownloadStatus::Processing,
            section_index,
            total_sections,
        );

        find_output(section_dir, &task.format).await.ok_or_else(|| {
            CommandError::new(
                "OUTPUT_MISSING",
                "The clip finished but no output file was produced. Try a slightly longer range.",
            )
        })
    }

    async fn execute(
        &self,
        task: &DownloadTask,
        control: &TaskControl,
    ) -> Result<Outcome, CommandError> {
        let settings = lock(&self.settings).clone();

        let yt_dlp_bin = binaries::resolve(Tool::YtDlp, &settings).ok_or_else(|| {
            CommandError::new(
                "YTDLP_MISSING",
                "yt-dlp was not found. Install it or set its location in Settings.",
            )
        })?;
        let ffmpeg_bin = binaries::resolve(Tool::Ffmpeg, &settings).ok_or_else(|| {
            CommandError::new(
                "FFMPEG_MISSING",
                "FFmpeg is required to cut sections. Set its location in Settings.",
            )
        })?;
        let ffmpeg_dir = ffmpeg_bin.parent().map(|p| p.to_path_buf());

        let output_dir = PathBuf::from(&settings.output_dir);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| CommandError::new("OUTPUT_DIR_ERROR", err.to_string()))?;

        let tmp_root = output_dir.join(".cutline-tmp");
        let tmp_dir = tmp_root.join(&task.id);
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .map_err(|err| CommandError::new("TEMP_DIR_ERROR", err.to_string()))?;

        let sections = task.effective_sections();
        let total = sections.len();
        let mut parts: Vec<PathBuf> = Vec::with_capacity(total);

        for (index, section) in sections.iter().enumerate() {
            let section_dir = tmp_dir.join(format!("part{}", index));
            tokio::fs::create_dir_all(&section_dir)
                .await
                .map_err(|err| CommandError::new("TEMP_DIR_ERROR", err.to_string()))?;

            let part = self
                .run_section(
                    task,
                    control,
                    &settings,
                    section,
                    index,
                    total,
                    &section_dir,
                    &tmp_root,
                    &tmp_dir,
                    &yt_dlp_bin,
                    ffmpeg_dir.as_deref(),
                )
                .await?;
            parts.push(part);
        }

        let produced = if parts.len() == 1 {
            parts.remove(0)
        } else {
            let merged = tmp_dir.join("merged.mp4");
            concat_sections(&ffmpeg_bin, &parts, &merged).await?;
            merged
        };

        let ext = produced
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| task.format.clone());
        let base = sanitize_filename(&task.file_base);
        let destination = unique_path(&output_dir, &base, &ext).await;

        move_file(&produced, &destination).await.map_err(|err| {
            CommandError::new(
                "OUTPUT_WRITE_FAILED",
                "Could not save the clip to the output folder.",
            )
            .with_detail(err.to_string())
        })?;

        let size = tokio::fs::metadata(&destination)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        let probe = match binaries::resolve(Tool::Ffprobe, &settings) {
            Some(ffprobe) => ffmpeg::probe_media(&ffprobe, &destination).await,
            None => None,
        };

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        cleanup_tmp_root(&tmp_root).await;

        Ok(Outcome {
            path: destination,
            size,
            duration_ms: probe.as_ref().and_then(|p| p.duration_ms),
            has_audio: probe.as_ref().map(|p| p.has_audio).unwrap_or(false),
            has_video: probe.as_ref().map(|p| p.has_video).unwrap_or(false),
        })
    }

    fn apply_progress_scaled(
        &self,
        id: &str,
        progress: &Progress,
        stage: DownloadStatus,
        section_index: usize,
        total_sections: usize,
    ) {
        let snapshot = {
            let mut inner = lock(&self.inner);
            let Some(task) = inner.tasks.iter_mut().find(|t| t.id == id) else {
                return;
            };
            if matches!(
                task.status,
                DownloadStatus::Completed | DownloadStatus::Cancelled | DownloadStatus::Failed
            ) {
                return;
            }
            task.status = stage;
            if progress.downloaded.is_some() {
                task.downloaded_bytes = progress.downloaded;
            }
            if let Some(tot) = progress.total.or(progress.estimate) {
                task.total_bytes = Some(tot);
            }
            if progress.speed.is_some() {
                task.speed_bps = progress.speed;
            }
            task.eta_secs = progress.eta;
            let local = progress.ratio.unwrap_or_else(|| match (task.downloaded_bytes, task.total_bytes) {
                (Some(done), Some(total)) if total > 0 => {
                    (done as f32 / total as f32).clamp(0.0, 1.0)
                }
                _ => 0.0,
            });
            let scaled = if total_sections > 1 {
                ((section_index as f32 + local) / total_sections as f32).clamp(0.0, 0.995)
            } else {
                local.clamp(0.0, 0.995)
            };
            task.progress = task.progress.max(scaled);
            task.clone()
        };
        self.emit_snapshot(snapshot);
    }

    fn emit_snapshot(&self, task: DownloadTask) {
        let _ = self.app.emit("download:update", task);
    }

    pub fn cancel(&self, id: &str) -> Result<(), CommandError> {
        let control = lock(&self.inner).controls.get(id).cloned();
        if let Some(control) = control {
            control.cancelled.store(true, Ordering::SeqCst);
            control.cancel.notify_waiters();
            if let Some(pid) = *lock(&control.pid) {
                process_manager::kill_tree(pid);
            }
            return Ok(());
        }

        let snapshot = {
            let mut inner = lock(&self.inner);
            let Some(task) = inner.tasks.iter_mut().find(|t| t.id == id) else {
                return Err(CommandError::new("DOWNLOAD_NOT_FOUND", "That download no longer exists."));
            };
            if task.status == DownloadStatus::Queued {
                task.status = DownloadStatus::Cancelled;
                task.finished_at = Some(now_ms());
            }
            task.clone()
        };
        self.emit_snapshot(snapshot);
        Ok(())
    }

    pub fn retry(&self, id: &str) -> Result<DownloadTask, CommandError> {
        let snapshot = {
            let mut inner = lock(&self.inner);
            let Some(task) = inner.tasks.iter_mut().find(|t| t.id == id) else {
                return Err(CommandError::new("DOWNLOAD_NOT_FOUND", "That download no longer exists."));
            };
            if matches!(
                task.status,
                DownloadStatus::Queued
                    | DownloadStatus::Fetching
                    | DownloadStatus::Processing
                    | DownloadStatus::Completed
            ) {
                return Err(CommandError::new(
                    "DOWNLOAD_BUSY",
                    "Only failed or cancelled downloads can be retried.",
                ));
            }
            task.reset_for_retry();
            task.clone()
        };
        self.emit_snapshot(snapshot.clone());
        Ok(snapshot)
    }

    pub fn remove(&self, id: &str) -> Result<(), CommandError> {
        let _ = self.cancel(id);
        let mut inner = lock(&self.inner);
        let before = inner.tasks.len();
        inner.tasks.retain(|t| t.id != id);
        if inner.tasks.len() == before {
            return Err(CommandError::new("DOWNLOAD_NOT_FOUND", "That download no longer exists."));
        }
        Ok(())
    }

    pub fn clear_finished(&self) -> Vec<DownloadTask> {
        let mut inner = lock(&self.inner);
        inner.tasks.retain(|t| {
            matches!(
                t.status,
                DownloadStatus::Queued | DownloadStatus::Fetching | DownloadStatus::Processing
            )
        });
        inner.tasks.clone()
    }

    #[cfg(target_os = "ios")]
    async fn execute_ios(
        &self,
        task: &DownloadTask,
        control: &TaskControl,
    ) -> Result<Outcome, CommandError> {
        if control.cancelled.load(Ordering::SeqCst) {
            return Err(CommandError::new("CANCELLED", "Download cancelled."));
        }

        let settings = lock(&self.settings).clone();
        let output_dir = PathBuf::from(&settings.output_dir);
        tokio::fs::create_dir_all(&output_dir).await.map_err(|err| {
            CommandError::new("OUTPUT_DIR_ERROR", "Could not create Cutline Documents folder.")
                .with_detail(err.to_string())
        })?;

        let resolved = crate::services::ios_media::probe_with_streams(&task.url, &task.quality).await?;
        let video_url = resolved.video_url.ok_or_else(|| {
            CommandError::new(
                "NO_STREAM_URL",
                "Could not resolve a direct playable stream URL for this video on iOS.",
            )
        })?;

        let sections: Vec<DownloadSection> = if task.sections.is_empty() {
            vec![DownloadSection {
                start_ms: task.start_ms,
                end_ms: task.end_ms,
            }]
        } else {
            task.sections.clone()
        };
        let sections_json = serde_json::to_string(&sections)
            .map_err(|err| CommandError::new("SERIALIZE_ERROR", err.to_string()))?;

        let audio_only = task.format.eq_ignore_ascii_case("mp3")
            || task.format.eq_ignore_ascii_case("m4a");
        let ext = if audio_only { "m4a" } else { "mp4" };
        let base = sanitize_filename(&task.file_base);
        let destination = unique_path(&output_dir, &base, ext).await;

        self.apply_progress_scaled(&task.id, &Progress::empty(), DownloadStatus::Processing, 0, 1);

        crate::services::ios_media::export_clip_avfoundation(
            video_url,
            resolved.audio_url,
            resolved.user_agent,
            sections_json,
            destination.to_string_lossy().into_owned(),
            ext.to_string(),
            true,
        )
        .await?;

        let meta = tokio::fs::metadata(&destination).await.map_err(|err| {
            CommandError::new("OUTPUT_MISSING", "Exported clip could not be verified.")
                .with_detail(err.to_string())
        })?;

        let total_ms: u64 = sections
            .iter()
            .map(|s| s.end_ms.saturating_sub(s.start_ms))
            .sum();

        Ok(Outcome {
            path: destination,
            size: meta.len(),
            duration_ms: if total_ms > 0 { Some(total_ms) } else { None },
            has_audio: true,
            has_video: !audio_only,
        })
    }

    pub fn shutdown(&self) {
        let controls: Vec<TaskControl> = lock(&self.inner).controls.values().cloned().collect();
        for control in controls {
            control.cancelled.store(true, Ordering::SeqCst);
            control.cancel.notify_waiters();
            if let Some(pid) = *lock(&control.pid) {
                process_manager::kill_tree(pid);
            }
        }
    }
}

async fn cleanup_tmp_root(tmp_root: &Path) {
    let _ = tokio::fs::remove_dir(tmp_root).await;
}
