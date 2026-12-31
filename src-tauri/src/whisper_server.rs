//! 可选的 `whisper-server.exe` 常驻 sidecar（零画质/精度损失、空闲 TTL 自动卸载显存）。
//!
//! - 默认空闲 240 秒（可通过环境变量 `YTW_WHISPER_SERVER_IDLE_SECS` 调整；设为 `0` 禁用）；
//! - 自动在 `whisper-cli.exe` 同目录查找 `whisper-server.exe`，不存在时无感回退 CLI；
//! - 任何非取消异常都会关闭异常 sidecar 并返回 `Ok(None)`，由调用方无缝回退 `whisper-cli.exe`。

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::AppHandle;

use crate::tasks::{self, WhisperOutput};
use crate::tools;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_IDLE_TTL_SECS: u64 = 240;
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(200);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_SERVER_WAV_BYTES: u64 = 256 * 1024 * 1024;

/// 若某版 `whisper-server.exe` 被实测不返回真实词级 `words`，
/// 后续 `word_timestamps == true` 的任务直接跳过 server，避免反复双跑。
static SERVER_LACKS_WORD_TIMESTAMPS: LazyLock<Mutex<Option<PathBuf>>> =
    LazyLock::new(|| Mutex::new(None));

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServerKey {
    server_exe: PathBuf,
    model: PathBuf,
    cpu_only: bool,
    max_context: i32,
    language: String,
}

struct RunningServer {
    key: ServerKey,
    port: u16,
    child: Child,
    last_used: Instant,
    in_flight: bool,
}

static SERVER_STATE: LazyLock<Mutex<Option<RunningServer>>> = LazyLock::new(|| Mutex::new(None));
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);
static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("build loopback reqwest client")
    })
}

fn parse_idle_ttl_secs(raw: Option<&str>) -> u64 {
    match raw.map(str::trim) {
        Some(s) if !s.is_empty() => s.parse::<u64>().unwrap_or(DEFAULT_IDLE_TTL_SECS),
        _ => DEFAULT_IDLE_TTL_SECS,
    }
}

fn idle_ttl_secs() -> u64 {
    parse_idle_ttl_secs(std::env::var("YTW_WHISPER_SERVER_IDLE_SECS").ok().as_deref())
}

fn resolve_server_exe_with_ttl(whisper_cli: &Path, ttl_secs: u64) -> Option<PathBuf> {
    if ttl_secs == 0 {
        return None;
    }
    let candidate = whisper_cli.with_file_name("whisper-server.exe");
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn pick_free_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("无法分配 whisper-server 回环端口: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("获取回环端口失败: {e}"))?
        .port();
    Ok(port)
}

fn ensure_idle_watcher() {
    if WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("ytw-whisper-idle".into())
        .spawn(|| loop {
            std::thread::sleep(IDLE_CHECK_INTERVAL);
            let ttl = Duration::from_secs(idle_ttl_secs());
            if ttl.is_zero() {
                stop_sync();
            } else {
                stop_if_idle(ttl);
            }
        });
}

fn stop_if_idle(ttl: Duration) {
    let victim = {
        let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let should_stop = guard
            .as_ref()
            .is_some_and(|s| !s.in_flight && s.last_used.elapsed() >= ttl);
        if should_stop {
            guard.take()
        } else {
            None
        }
    };
    if let Some(mut s) = victim {
        let _ = s.child.kill();
        let _ = s.child.wait();
    }
}

pub fn stop_sync() {
    let victim = SERVER_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(mut s) = victim {
        let _ = s.child.kill();
        let _ = s.child.wait();
    }
}

/// 仅在非推理态卸载（供 `POST /whisper/unload` 默认调用，避免误杀正在进行的任务）。
pub fn stop_if_idle_now() -> bool {
    let victim = {
        let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|s| s.in_flight) {
            return false;
        }
        guard.take()
    };
    if let Some(mut s) = victim {
        let _ = s.child.kill();
        let _ = s.child.wait();
    }
    true
}

pub fn status_json() -> Value {
    let ttl = idle_ttl_secs();
    let guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(s) => json!({
            "running": true,
            "model": s.key.model.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            "port": s.port,
            "idleSeconds": if s.in_flight { 0 } else { s.last_used.elapsed().as_secs() },
            "idleTtlSeconds": ttl
        }),
        None => json!({
            "running": false,
            "model": Value::Null,
            "port": Value::Null,
            "idleSeconds": 0,
            "idleTtlSeconds": ttl
        }),
    }
}

struct InFlightGuard;

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.as_mut() {
            s.in_flight = false;
            s.last_used = Instant::now();
        }
    }
}

fn spawn_server_process(key: &ServerKey, port: u16, max_context_supported: bool) -> Result<Child, String> {
    let short_exe = tasks::to_short_path(&key.server_exe);
    let short_model = tasks::to_short_path(&key.model);
    let threads = if key.cpu_only {
        std::thread::available_parallelism()
            .map(|v| v.get().min(6))
            .unwrap_or(4)
    } else {
        4
    };
    let lang = if key.language.is_empty() || key.language == "auto" {
        "auto"
    } else {
        key.language.as_str()
    };

    let mut cmd = Command::new(&short_exe);
    cmd.args([
        "-m",
        &short_model.to_string_lossy(),
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "-t",
        &threads.to_string(),
        "-l",
        lang,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    if let Some(dir) = key.server_exe.parent().filter(|p| !p.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    if key.cpu_only {
        cmd.arg("-ng");
    }
    if key.max_context >= 0 && max_context_supported {
        cmd.args(["--max-context", &key.max_context.to_string()]);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 whisper-server.exe: {e}"))?;
    tasks::assign_pid_to_job(child.id());
    Ok(child)
}

async fn ensure_server_ready(
    app: &AppHandle,
    task_id: &str,
    key: &ServerKey,
) -> Result<Option<u16>, String> {
    // 1. 若已有匹配且存活的 server，直接复用并标记 in_flight
    {
        let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let reusable_port = if let Some(s) = guard.as_mut() {
            let alive = s.child.try_wait().ok().flatten().is_none();
            if alive && s.key == *key {
                s.in_flight = true;
                s.last_used = Instant::now();
                Some(s.port)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(port) = reusable_port {
            return Ok(Some(port));
        }
        // 参数不匹配或已退出，清理旧进程
        if let Some(mut old) = guard.take() {
            let _ = old.child.kill();
            let _ = old.child.wait();
        }
    }

    ensure_idle_watcher();

    // 2. 探测 server 是否支持 --max-context（避免老版本遇到未知参数启动失败或静默忽略 max_context=0）
    let probe_exe = key.server_exe.clone();
    let server_caps = tokio::task::spawn_blocking(move || tools::probe_whisper_capabilities(&probe_exe))
        .await
        .unwrap_or_default();
    if key.max_context >= 0 && !server_caps.max_context {
        tasks::patch(app, task_id, |t| {
            tasks::push_log(
                t,
                &format!(
                    "whisper-server 不支持 --max-context（请求 max_context={}），已回退 whisper-cli.exe",
                    key.max_context
                ),
            );
        });
        return Ok(None);
    }

    let port = pick_free_port()?;
    let child = spawn_server_process(key, port, server_caps.max_context)?;

    {
        let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(RunningServer {
            key: key.clone(),
            port,
            child,
            last_used: Instant::now(),
            in_flight: true,
        });
    }

    // 3. 轮询 http://127.0.0.1:<port>/ 等待就绪（最长 30 秒）
    let client = http_client();
    let health_url = format!("http://127.0.0.1:{port}/");
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if tasks::is_canceled(app, task_id) {
            stop_sync();
            return Err("任务已取消".into());
        }
        let exited = {
            let mut guard = SERVER_STATE.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(s) if s.port == port => s.child.try_wait().ok().flatten().is_some(),
                _ => true,
            }
        };
        if exited {
            stop_sync();
            return Err("whisper-server.exe 在就绪前退出".into());
        }
        if client
            .get(&health_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok()
        {
            return Ok(Some(port));
        }
        if Instant::now() >= deadline {
            stop_sync();
            return Err("等待 whisper-server.exe 启动超时（30s）".into());
        }
        tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
    }
}

fn build_multipart_body(boundary: &str, wav_bytes: &[u8], word_timestamps: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 640);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n",
    );

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"temperature\"\r\n\r\n0.0\r\n",
    );

    if word_timestamps {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"word_timestamps\"\r\n\r\ntrue\r\n",
        );
    }

    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

pub(crate) async fn transcribe_via_server(
    app: &AppHandle,
    task_id: &str,
    whisper_cli: &Path,
    model: &Path,
    wav: &Path,
    language: &str,
    cpu_only: bool,
    word_timestamps: bool,
    max_context: i32,
) -> Result<Option<WhisperOutput>, String> {
    let ttl_secs = idle_ttl_secs();
    let Some(server_exe) = resolve_server_exe_with_ttl(whisper_cli, ttl_secs) else {
        return Ok(None);
    };

    // 1) 若已知该 server 二进制不支持真实词级时间戳，直接释放显存并走 CLI（避免双跑）
    if word_timestamps {
        let lacks = SERVER_LACKS_WORD_TIMESTAMPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|p| p == &server_exe);
        if lacks {
            stop_sync();
            return Ok(None);
        }
    }

    // 2) 对超大 WAV (>256 MB) 在启动 server 前拦截，避免双份模型叠占 6GB 显存
    if let Ok(meta) = tokio::fs::metadata(wav).await {
        if meta.len() > MAX_SERVER_WAV_BYTES {
            tasks::patch(app, task_id, |t| {
                tasks::push_log(
                    t,
                    "WAV 超过 256 MB，跳过 whisper-server 内存缓冲，释放显存并回退 whisper-cli.exe",
                );
            });
            stop_sync();
            return Ok(None);
        }
    }

    let key = ServerKey {
        server_exe: server_exe.clone(),
        model: model.to_path_buf(),
        cpu_only,
        max_context,
        language: language.to_string(),
    };

    let port = match ensure_server_ready(app, task_id, &key).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(None),
        Err(e) if tasks::is_canceled(app, task_id) => return Err(e),
        Err(e) => {
            tasks::patch(app, task_id, |t| {
                tasks::push_log(t, &format!("whisper-server 启动失败，回退 whisper-cli.exe: {e}"));
            });
            stop_sync();
            return Ok(None);
        }
    };
    let _in_flight = InFlightGuard;

    let wav_bytes = match tokio::fs::read(wav).await {
        Ok(b) => b,
        Err(e) => {
            tasks::patch(app, task_id, |t| {
                tasks::push_log(t, &format!("读取 WAV 失败，释放显存并回退 whisper-cli.exe: {e}"));
            });
            stop_sync();
            return Ok(None);
        }
    };
    let boundary = format!("----ytw-whisper-{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_body(&boundary, &wav_bytes, word_timestamps);
    drop(wav_bytes);
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let url = format!("http://127.0.0.1:{port}/inference");

    let notify = tasks::cancel_notifier(app, task_id);
    let notified = notify.notified();
    tokio::pin!(notified);
    if tasks::is_canceled(app, task_id) {
        stop_sync();
        return Err("任务已取消".into());
    }

    let send_fut = http_client()
        .post(&url)
        .header("Content-Type", content_type)
        .body(body)
        .send();

    let resp = tokio::select! {
        res = send_fut => match res {
            Ok(r) => r,
            Err(e) => {
                if tasks::is_canceled(app, task_id) {
                    stop_sync();
                    return Err("任务已取消".into());
                }
                tasks::patch(app, task_id, |t| {
                    tasks::push_log(t, &format!("whisper-server 请求失败，回退 whisper-cli.exe: {e}"));
                });
                stop_sync();
                return Ok(None);
            }
        },
        _ = &mut notified => {
            stop_sync();
            return Err("任务已取消".into());
        }
    };

    if !resp.status().is_success() {
        let status = resp.status();
        tasks::patch(app, task_id, |t| {
            tasks::push_log(
                t,
                &format!("whisper-server 返回异常状态 {status}，回退 whisper-cli.exe"),
            );
        });
        stop_sync();
        return Ok(None);
    }

    let text = tokio::select! {
        res = resp.text() => match res {
            Ok(t) => t,
            Err(e) => {
                if tasks::is_canceled(app, task_id) {
                    stop_sync();
                    return Err("任务已取消".into());
                }
                tasks::patch(app, task_id, |t| {
                    tasks::push_log(t, &format!("读取 whisper-server 响应失败，回退 whisper-cli.exe: {e}"));
                });
                stop_sync();
                return Ok(None);
            }
        },
        _ = &mut notified => {
            stop_sync();
            return Err("任务已取消".into());
        }
    };

    if tasks::is_canceled(app, task_id) {
        return Err("任务已取消".into());
    }

    let verbose: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            tasks::patch(app, task_id, |t| {
                tasks::push_log(t, &format!("解析 whisper-server JSON 失败，回退 whisper-cli.exe: {e}"));
            });
            stop_sync();
            return Ok(None);
        }
    };

    let (srt_content, ojf_value) = match verbose_json_to_srt_and_ojf(&verbose, word_timestamps) {
        Ok(pair) => pair,
        Err(e) => {
            tasks::patch(app, task_id, |t| {
                tasks::push_log(
                    t,
                    &format!("转换 whisper-server 输出失败，释放显存并回退 whisper-cli.exe: {e}"),
                );
            });
            if e.contains("缺少真实词级时间戳") {
                *SERVER_LACKS_WORD_TIMESTAMPS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(server_exe.clone());
            }
            stop_sync();
            return Ok(None);
        }
    };

    let prefix = wav.with_extension("");
    let srt_path = prefix.with_extension("srt");
    if let Err(e) = std::fs::write(&srt_path, srt_content) {
        return Err(format!("写入 SRT 文件失败: {e}"));
    }

    let json_path = if word_timestamps {
        let p = prefix.with_extension("json");
        let serialized = serde_json::to_string_pretty(&ojf_value)
            .map_err(|e| format!("序列化 words JSON 失败: {e}"))?;
        std::fs::write(&p, serialized).map_err(|e| format!("写入 words JSON 失败: {e}"))?;
        Some(p)
    } else {
        None
    };

    Ok(Some(WhisperOutput {
        srt_path,
        json_path,
    }))
}

fn sec_to_ms(secs: f64) -> i64 {
    if !secs.is_finite() || secs <= 0.0 {
        0
    } else {
        (secs * 1000.0).round() as i64
    }
}

pub(crate) fn format_srt_timestamp(secs: f64) -> String {
    let total_ms = if !secs.is_finite() || secs <= 0.0 {
        0u64
    } else {
        (secs * 1000.0).round() as u64
    };
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1000;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

pub(crate) fn verbose_json_to_srt_and_ojf(
    verbose: &Value,
    require_real_words: bool,
) -> Result<(String, Value), String> {
    let segments = verbose
        .get("segments")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "verbose_json 缺少 segments 数组".to_string())?;

    let mut srt = String::new();
    let mut srt_idx = 1usize;
    let mut transcription = Vec::with_capacity(segments.len());

    for seg in segments {
        let start = seg.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let end = seg
            .get("end")
            .and_then(|v| v.as_f64())
            .unwrap_or(start)
            .max(start);
        let raw_text = seg.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let trimmed = raw_text.trim();
        let from_ts = format_srt_timestamp(start);
        let to_ts = format_srt_timestamp(end);
        let start_ms = sec_to_ms(start);
        let end_ms = sec_to_ms(end).max(start_ms);

        if !trimmed.is_empty() {
            srt.push_str(&format!("{srt_idx}\n{from_ts} --> {to_ts}\n{trimmed}\n\n"));
            srt_idx += 1;
        }

        let tokens = if require_real_words {
            match extract_real_word_tokens(seg, start, end) {
                Some(t) => t,
                None if trimmed.is_empty() => Vec::new(),
                None => {
                    return Err("verbose_json 缺少真实词级时间戳 (words)".to_string());
                }
            }
        } else {
            Vec::new()
        };
        transcription.push(json!({
            "timestamps": { "from": from_ts, "to": to_ts },
            "offsets": { "from": start_ms, "to": end_ms },
            "text": raw_text,
            "tokens": tokens
        }));
    }

    let language = verbose
        .get("language")
        .and_then(|v| v.as_str())
        .unwrap_or("en");
    let ojf = json!({
        "systeminfo": "whisper-server sidecar",
        "result": { "language": language },
        "transcription": transcription
    });

    Ok((srt, ojf))
}

fn extract_real_word_tokens(seg: &Value, seg_start: f64, _seg_end: f64) -> Option<Vec<Value>> {
    let words = seg.get("words").and_then(|v| v.as_array())?;
    if words.is_empty() {
        return None;
    }
    let any_leading_ws = words.iter().any(|w| {
        w.get("word")
            .or_else(|| w.get("text"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.starts_with(char::is_whitespace))
    });
    let mut out = Vec::with_capacity(words.len());
    for w in words {
        let raw_w = w
            .get("word")
            .or_else(|| w.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if raw_w.trim().is_empty() {
            continue;
        }
        let tok_text = if !any_leading_ws {
            format!(" {raw_w}")
        } else {
            raw_w.to_string()
        };
        let ws = w.get("start").and_then(|v| v.as_f64()).unwrap_or(seg_start);
        let we = w
            .get("end")
            .and_then(|v| v.as_f64())
            .unwrap_or(ws)
            .max(ws);
        let w_from_ms = sec_to_ms(ws);
        let w_to_ms = sec_to_ms(we).max(w_from_ms);
        let prob = w
            .get("probability")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0);
        out.push(json!({
            "text": tok_text,
            "timestamps": {
                "from": format_srt_timestamp(ws),
                "to": format_srt_timestamp(we)
            },
            "offsets": { "from": w_from_ms, "to": w_to_ms },
            "id": 0,
            "p": prob,
            "t_dtw": -1
        }));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_srt_timestamp_formats_expected_values() {
        assert_eq!(format_srt_timestamp(0.0), "00:00:00,000");
        assert_eq!(format_srt_timestamp(1.234), "00:00:01,234");
        assert_eq!(format_srt_timestamp(3661.5), "01:01:01,500");
        assert_eq!(format_srt_timestamp(-2.0), "00:00:00,000");
    }

    #[test]
    fn verbose_json_to_srt_and_ojf_produces_compatible_output() {
        let verbose = json!({
            "language": "en",
            "segments": [
                {
                    "id": 0,
                    "start": 0.5,
                    "end": 2.1,
                    "text": " Hello world.",
                    "words": [
                        { "word": "Hello", "start": 0.5, "end": 1.0, "probability": 0.99 },
                        { "word": "world.", "start": 1.05, "end": 2.1, "probability": 0.98 }
                    ]
                }
            ]
        });

        let (srt, ojf) = verbose_json_to_srt_and_ojf(&verbose, true).unwrap();
        assert!(srt.contains("1\n00:00:00,500 --> 00:00:02,100\nHello world.\n"));

        let seg0 = &ojf["transcription"][0];
        assert_eq!(seg0["text"], " Hello world.");
        assert_eq!(seg0["offsets"]["from"], 500);
        assert_eq!(seg0["offsets"]["to"], 2100);
        assert_eq!(seg0["timestamps"]["from"], "00:00:00,500");
        assert_eq!(seg0["timestamps"]["to"], "00:00:02,100");

        let tokens = seg0["tokens"].as_array().unwrap();
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0]["text"], " Hello");
        assert_eq!(tokens[0]["offsets"]["from"], 500);
        assert_eq!(tokens[0]["offsets"]["to"], 1000);
        assert_eq!(tokens[1]["text"], " world.");
        assert_eq!(tokens[1]["offsets"]["from"], 1050);
        assert_eq!(tokens[1]["offsets"]["to"], 2100);

        // Missing words with require_real_words=true must fail so caller falls back to whisper-cli.exe
        let missing_words = json!({
            "language": "en",
            "segments": [{ "id": 0, "start": 0.0, "end": 1.0, "text": "No word timings" }]
        });
        assert!(verbose_json_to_srt_and_ojf(&missing_words, true).is_err());
        assert!(verbose_json_to_srt_and_ojf(&missing_words, false).is_ok());
    }

    #[test]
    fn server_disabled_when_ttl_zero_or_binary_missing() {
        assert_eq!(parse_idle_ttl_secs(None), 240);
        assert_eq!(parse_idle_ttl_secs(Some("0")), 0);
        assert_eq!(parse_idle_ttl_secs(Some("90")), 90);
        assert_eq!(parse_idle_ttl_secs(Some("bad")), 240);

        let dir = std::env::temp_dir().join(format!("ytw-srv-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("whisper-cli.exe");
        std::fs::write(&cli, b"").unwrap();

        // Missing sibling whisper-server.exe -> None
        assert!(resolve_server_exe_with_ttl(&cli, 240).is_none());

        // Present sibling whisper-server.exe, but TTL == 0 -> None
        let srv = dir.join("whisper-server.exe");
        std::fs::write(&srv, b"").unwrap();
        assert!(resolve_server_exe_with_ttl(&cli, 0).is_none());

        // Present sibling whisper-server.exe and TTL > 0 -> Some(srv)
        assert_eq!(resolve_server_exe_with_ttl(&cli, 240), Some(srv));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
