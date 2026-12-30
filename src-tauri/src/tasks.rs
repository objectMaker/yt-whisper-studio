use crate::cookies;
use crate::settings::Settings;
use crate::tools;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Notify, Semaphore};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_LINE_BYTES: usize = 16 * 1024;
const STALE_TEMP_AGE: Duration = Duration::from_secs(3600);

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type Handle = *mut c_void;
    type Bool = i32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_counters: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> Bool;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: Bool,
            dw_process_id: u32,
        ) -> Handle;
        fn CloseHandle(h_object: Handle) -> Bool;
    }

    struct WinJobObject(Handle);
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    static JOB: OnceLock<Option<WinJobObject>> = OnceLock::new();

    fn get_or_init() -> Option<Handle> {
        JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                eprintln!("[job] CreateJobObjectW failed");
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                eprintln!("[job] SetInformationJobObject failed");
                return None;
            }
            Some(WinJobObject(job))
        })
        .as_ref()
        .map(|j| j.0)
    }

    pub fn init() {
        let _ = get_or_init();
    }

    pub fn assign_pid(pid: u32) {
        let Some(job) = get_or_init() else {
            return;
        };
        unsafe {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if !proc_handle.is_null() {
                let _ = AssignProcessToJobObject(job, proc_handle);
                let _ = CloseHandle(proc_handle);
            }
        }
    }
}

pub fn init_job_object() {
    #[cfg(windows)]
    win_job::init();
}

pub(crate) fn assign_pid_to_job(pid: u32) {
    #[cfg(windows)]
    win_job::assign_pid(pid);
    #[cfg(not(windows))]
    let _ = pid;
}

pub struct AppState {
    pub settings: Mutex<Settings>,
    pub tasks: Mutex<HashMap<String, Task>>,
    pub pids: Mutex<HashMap<String, u32>>,
    pub browser_lock: Mutex<()>,
    /// 被用户暂停的资源下载（键为 kind:id）
    pub canceled_assets: Mutex<HashSet<String>>,
    /// 任务列表有变更，等待落盘
    pub tasks_dirty: std::sync::atomic::AtomicBool,
    /// 工具链探测状态缓存
    pub toolchain_cache: Mutex<Option<tools::ToolchainStatus>>,
    /// 转录串行信号量（容量 1，覆盖 download+transcribe 与独立 transcribe）
    pub transcribe_sem: Arc<Semaphore>,
    /// 下载并发信号量（容量为 settings.concurrency.clamp(1, 3)）
    pub download_sem: Arc<Semaphore>,
    /// 正在进行的下载 URL 集合，防止相同链接同时争抢 .part 文件
    pub active_urls: Mutex<HashSet<String>>,
    /// 取消/暂停唤醒通知器，让重试退避与信号量排队能立即响应
    pub cancel_notifiers: Mutex<HashMap<String, Arc<Notify>>>,
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        let download_cap = settings.concurrency.clamp(1, 3) as usize;
        Self {
            settings: Mutex::new(settings),
            tasks: Mutex::new(HashMap::new()),
            pids: Mutex::new(HashMap::new()),
            browser_lock: Mutex::new(()),
            canceled_assets: Mutex::new(HashSet::new()),
            tasks_dirty: std::sync::atomic::AtomicBool::new(false),
            toolchain_cache: Mutex::new(None),
            transcribe_sem: Arc::new(Semaphore::new(1)),
            download_sem: Arc::new(Semaphore::new(download_cap)),
            active_urls: Mutex::new(HashSet::new()),
            cancel_notifiers: Mutex::new(HashMap::new()),
        }
    }
}

pub fn validate_output_dir(output_dir: &str) -> Result<PathBuf, String> {
    let trimmed = output_dir.trim();
    if trimmed.is_empty() {
        return Err("请先在「设置」中选择输出目录（建议选择非 C 盘，例如 E:\\yt-videos）".into());
    }
    Ok(PathBuf::from(trimmed))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub url: Option<String>,
    pub stage: String,
    pub progress: f64,
    pub speed: String,
    pub eta: String,
    pub message: String,
    pub file_path: Option<String>,
    pub srt_path: Option<String>,
    #[serde(default)]
    pub words_json_path: Option<String>,
    pub error: Option<String>,
    pub model: Option<String>,
    pub created_at: u64,
    /// 下载开始时间（毫秒时间戳）
    pub download_started_at: Option<u64>,
    /// 视频下载耗时（秒）
    pub download_seconds: Option<f64>,
    /// 音频转码耗时（秒）
    pub audio_seconds: Option<f64>,
    /// 字幕转录耗时（秒）
    pub transcribe_seconds: Option<f64>,
    /// 成品文件大小（字节）
    pub file_size: Option<u64>,
    /// 下载任务创建时选定的处理选项，供重试/继续时复用
    #[serde(default)]
    pub extract_mp3: bool,
    #[serde(default)]
    pub transcribe: bool,
    #[serde(default = "default_true")]
    pub word_timestamps: bool,
    /// 创建任务时的参数快照，供重试/继续时原样保留（避免静默降级画质或重置 max_context）
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub max_context: Option<i32>,
    #[serde(default)]
    pub open_folder: Option<bool>,
    pub log: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Task {
    fn new(id: String, kind: &str) -> Self {
        Self {
            id,
            kind: kind.into(),
            title: String::new(),
            url: None,
            stage: "queued".into(),
            progress: 0.0,
            speed: String::new(),
            eta: String::new(),
            message: "排队中".into(),
            file_path: None,
            srt_path: None,
            words_json_path: None,
            error: None,
            model: None,
            created_at: now_ms(),
            download_started_at: None,
            download_seconds: None,
            audio_seconds: None,
            transcribe_seconds: None,
            file_size: None,
            extract_mp3: false,
            transcribe: false,
            word_timestamps: true,
            quality: None,
            language: None,
            max_context: None,
            open_folder: None,
            log: Vec::new(),
        }
    }
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct DownloadOptions {
    #[serde(default)]
    pub extract_mp3: Option<bool>,
    #[serde(default)]
    pub transcribe: Option<bool>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TranscribeOptions {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default, alias = "word_timestamps")]
    pub word_timestamps: Option<bool>,
    #[serde(default, alias = "max_context")]
    pub max_context: Option<i32>,
    #[serde(default, alias = "open_folder")]
    pub open_folder: Option<bool>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn uid() -> String {
    format!("t{}", uuid::Uuid::new_v4().simple())
}

pub fn patch<F: FnOnce(&mut Task)>(app: &AppHandle, id: &str, f: F) {
    let state = app.state::<AppState>();
    let snapshot = {
        let mut map = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(id) {
            Some(t) => {
                f(t);
                Some(t.clone())
            }
            None => None,
        }
    };
    if let Some(t) = snapshot {
        state
            .tasks_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = app.emit("task-updated", t);
    }
}

pub(crate) fn cancel_notifier(app: &AppHandle, id: &str) -> Arc<Notify> {
    let state = app.state::<AppState>();
    let mut map = state
        .cancel_notifiers
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(id.to_string())
        .or_insert_with(|| Arc::new(Notify::new()))
        .clone()
}

fn remove_cancel_notifier(app: &AppHandle, id: &str) {
    app.state::<AppState>()
        .cancel_notifiers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
}

async fn sleep_or_cancel(app: &AppHandle, id: &str, dur: Duration) -> bool {
    if is_canceled(app, id) {
        return true;
    }
    let notify = cancel_notifier(app, id);
    let notified = notify.notified();
    tokio::pin!(notified);
    if is_canceled(app, id) {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => is_canceled(app, id),
        _ = notified => true,
    }
}

async fn acquire_permit_or_cancel<'a>(
    app: &AppHandle,
    id: &str,
    sem: &'a Semaphore,
) -> Option<tokio::sync::SemaphorePermit<'a>> {
    if is_canceled(app, id) {
        return None;
    }
    let notify = cancel_notifier(app, id);
    let notified = notify.notified();
    tokio::pin!(notified);
    if is_canceled(app, id) {
        return None;
    }
    tokio::select! {
        permit = sem.acquire() => {
            if is_canceled(app, id) {
                None
            } else {
                permit.ok()
            }
        }
        _ = notified => None,
    }
}

struct ActiveUrlGuard {
    app: AppHandle,
    url: String,
}

impl Drop for ActiveUrlGuard {
    fn drop(&mut self) {
        app_remove_active_url(&self.app, &self.url);
    }
}

fn app_remove_active_url(app: &AppHandle, url: &str) {
    app.state::<AppState>()
        .active_urls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(url);
}

struct PidGuard<'a> {
    app: &'a AppHandle,
    task_id: String,
    pid: u32,
}

impl<'a> Drop for PidGuard<'a> {
    fn drop(&mut self) {
        let state = self.app.state::<AppState>();
        let mut map = state.pids.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.task_id).copied() == Some(self.pid) {
            map.remove(&self.task_id);
        }
    }
}

fn kill_pid_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/F", "/T", "/PID", &pid.to_string()]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.output();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

pub fn kill_all_active_pids(app: &AppHandle) {
    let pids: Vec<u32> = {
        let state = app.state::<AppState>();
        let mut map = state.pids.lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, pid)| pid).collect()
    };
    for pid in pids {
        kill_pid_tree(pid);
    }
}

/// 清理应用临时目录中超过 1 小时的遗留 ytw-*.txt（含 ytw-path-*.txt）文件。
pub fn sweep_stale_temp_files(app: &AppHandle) {
    let dir = tools::app_tmp_dir(app);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("ytw-") && name.ends_with(".txt")) {
            continue;
        }
        let is_stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .map(|age| age >= STALE_TEMP_AGE)
            .unwrap_or(false);
        if is_stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub(crate) fn push_log(task: &mut Task, line: &str) {
    let trimmed = line.trim_end();
    if trimmed.is_empty() {
        return;
    }
    task.log.push(trimmed.to_string());
    if task.log.len() > 200 {
        let overflow = task.log.len() - 200;
        task.log.drain(0..overflow);
    }
}

pub(crate) fn is_canceled(app: &AppHandle, id: &str) -> bool {
    let state = app.state::<AppState>();
    let map = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
    map.get(id)
        .map(|t| t.stage == "canceled" || t.stage == "paused")
        .unwrap_or(false)
}

pub fn cancel(app: &AppHandle, id: &str) {
    // 下载任务用「暂停」语义：保留 .part，稍后可继续；转录任务没有断点，直接取消。
    let is_download = {
        let state = app.state::<AppState>();
        let map = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|t| t.kind == "download").unwrap_or(false)
    };
    patch(app, id, |t| {
        t.speed.clear();
        t.eta.clear();
        if is_download {
            t.stage = "paused".into();
            t.message = "已暂停，可点击继续".into();
        } else {
            t.stage = "canceled".into();
            t.message = "正在取消…".into();
        }
    });
    // 立即唤醒重试退避或信号量排队中的任务
    cancel_notifier(app, id).notify_waiters();
    let pid = {
        let state = app.state::<AppState>();
        let p = state.pids.lock().unwrap_or_else(|e| e.into_inner()).get(id).copied();
        p
    };
    if let Some(pid) = pid {
        // 异步放到后台线程执行 taskkill，避免阻塞 UI 或控制 API 线程
        std::thread::spawn(move || kill_pid_tree(pid));
    }
}

fn tasks_file(app: &AppHandle) -> PathBuf {
    crate::tools::app_data_dir(app).join("tasks.json")
}

/// 把当前任务列表落盘，供下次启动恢复。
pub fn save_tasks(app: &AppHandle) {
    let list = {
        let state = app.state::<AppState>();
        let map = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<Task> = map.values().cloned().collect();
        list.sort_by_key(|t| t.created_at);
        list
    };
    let Ok(text) = serde_json::to_string(&list) else {
        return;
    };
    let path = tasks_file(app);
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 启动时恢复历史任务。上次未完成的任务标记为可继续/可重试，而不是一直转圈。
pub fn restore_tasks(app: &AppHandle) {
    let Ok(text) = std::fs::read_to_string(tasks_file(app)) else {
        return;
    };
    let Ok(list) = serde_json::from_str::<Vec<Task>>(&text) else {
        return;
    };
    let state = app.state::<AppState>();
    let mut map = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
    for mut t in list {
        let was_active = matches!(
            t.stage.as_str(),
            "queued" | "preparing" | "downloading" | "extracting" | "transcribing"
        );
        if was_active {
            if t.kind == "download" {
                t.stage = "paused".into();
                t.message = "上次未完成，可点击继续".into();
            } else {
                t.stage = "error".into();
                t.message = "上次未完成，可点击重试".into();
            }
            t.speed.clear();
            t.eta.clear();
        }
        map.insert(t.id.clone(), t);
    }
}

fn reset_for_retry(app: &AppHandle, id: &str) {
    patch(app, id, |t| {
        t.stage = "queued".into();
        t.progress = 0.0;
        t.speed.clear();
        t.eta.clear();
        t.error = None;
        t.srt_path = None;
        t.words_json_path = None;
        t.download_started_at = None;
        t.download_seconds = None;
        t.audio_seconds = None;
        t.transcribe_seconds = None;
        t.message = "准备重新开始…".into();
        push_log(t, "— 重新开始 —");
    });
}

/// 失败/暂停后的「继续」：下载走 yt-dlp 断点续传，转录重新执行。
pub fn retry(app: &AppHandle, id: &str) -> Result<(), String> {
    let (task, output_dir) = {
        let state = app.state::<AppState>();
        let task = state
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| "任务不存在".to_string())?;
        let output_dir = state
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_dir
            .clone();
        (task, output_dir)
    };
    if matches!(
        task.stage.as_str(),
        "queued" | "preparing" | "downloading" | "extracting" | "transcribing"
    ) {
        return Err("任务正在进行中".into());
    }
    let app2 = app.clone();
    let id2 = id.to_string();
    if task.kind == "download" {
        validate_output_dir(&output_dir)?;
        let url = task.url.clone().ok_or_else(|| "任务缺少链接".to_string())?;
        {
            let state = app.state::<AppState>();
            let mut active = state.active_urls.lock().unwrap_or_else(|e| e.into_inner());
            if !active.insert(url.clone()) {
                return Err("该链接已在下载队列中，请勿重复提交".into());
            }
        }
        let url_guard = ActiveUrlGuard {
            app: app.clone(),
            url: url.clone(),
        };
        let opts = DownloadOptions {
            extract_mp3: Some(task.extract_mp3),
            transcribe: Some(task.transcribe),
            quality: task.quality.clone(),
            model: task.model.clone(),
        };
        reset_for_retry(app, id);
        tauri::async_runtime::spawn(async move {
            let _url_guard = url_guard;
            if let Err(e) = do_download(&app2, &id2, &url, &opts).await {
                if !is_canceled(&app2, &id2) {
                    patch(&app2, &id2, |t| {
                        t.stage = "error".into();
                        t.error = Some(e.clone());
                        t.message = e;
                    });
                }
            }
            remove_cancel_notifier(&app2, &id2);
        });
    } else {
        let path = task
            .file_path
            .clone()
            .ok_or_else(|| "任务缺少源文件".to_string())?;
        let needs_fallback_tmp = Path::new(&path)
            .parent()
            .map(|p| p.as_os_str().is_empty())
            .unwrap_or(true);
        if needs_fallback_tmp {
            validate_output_dir(&output_dir)?;
        }
        let opts = TranscribeOptions {
            model: task.model.clone(),
            language: task.language.clone(),
            word_timestamps: Some(task.word_timestamps),
            max_context: task.max_context,
            open_folder: task.open_folder,
        };
        reset_for_retry(app, id);
        tauri::async_runtime::spawn(async move {
            if let Err(e) = do_transcribe(&app2, &id2, Path::new(&path), &opts).await {
                if is_canceled(&app2, &id2) {
                    patch(&app2, &id2, |t| {
                        t.stage = "canceled".into();
                        t.message = "已取消".into();
                    });
                } else {
                    patch(&app2, &id2, |t| {
                        t.stage = "error".into();
                        t.error = Some(e.clone());
                        t.message = e;
                    });
                }
            }
            remove_cancel_notifier(&app2, &id2);
        });
    }
    Ok(())
}

async fn read_lines_bounded<R: AsyncRead + Unpin>(
    reader: R,
    tx: UnboundedSender<String>,
    max_line_bytes: usize,
) {
    // 不能用 lines()：子进程在中文 Windows 上按 GBK 输出，
    // 标题里的全角字符不是合法 UTF-8，严格解码会直接结束读取、关闭管道，
    // 导致 yt-dlp 写进度时报 [Errno 22] 并退出 120。
    // 同时按 \n 与 \r 切分并施加单行字节上限，防止 \r 进度条无限撑爆内存。
    let mut reader = BufReader::new(reader);
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = match reader.fill_buf().await {
            Ok([]) => break,
            Ok(data) => data,
            Err(_) => break,
        };
        let mut consumed = 0usize;
        let len = chunk.len();
        for &b in chunk {
            consumed += 1;
            if b == b'\n' || b == b'\r' {
                if !truncated && !buf.is_empty() {
                    let line = String::from_utf8_lossy(&buf).to_string();
                    if tx.send(line).is_err() {
                        return;
                    }
                }
                buf.clear();
                truncated = false;
            } else if !truncated {
                if buf.len() < max_line_bytes {
                    buf.push(b);
                } else {
                    let line = String::from_utf8_lossy(&buf).to_string();
                    if tx.send(line).is_err() {
                        return;
                    }
                    buf.clear();
                    truncated = true;
                }
            }
        }
        debug_assert_eq!(consumed, len);
        reader.consume(consumed);
    }
    if !truncated && !buf.is_empty() {
        let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
    }
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(reader: R, tx: UnboundedSender<String>) {
    tokio::spawn(read_lines_bounded(reader, tx, MAX_LINE_BYTES));
}

async fn run_process<F: FnMut(&str)>(
    app: &AppHandle,
    task_id: &str,
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    mut on_line: F,
) -> Result<i32, String> {
    if is_canceled(app, task_id) {
        return Ok(-1);
    }
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // 强制 Python 系工具（yt-dlp）用 UTF-8 输出，避免中文 Windows 下回落到 GBK
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {}: {e}", exe.display()))?;
    let _pid_guard = child.id().map(|pid| {
        assign_pid_to_job(pid);
        app.state::<AppState>()
            .pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task_id.to_string(), pid);
        PidGuard {
            app,
            task_id: task_id.to_string(),
            pid,
        }
    });
    // 注册 PID 后立即二次检查取消状态，消除 cancel/spawn 竞态窗口
    if is_canceled(app, task_id) {
        if let Some(pid) = child.id() {
            let _ = child.start_kill();
            std::thread::spawn(move || kill_pid_tree(pid));
        }
        return Ok(-1);
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(out) = child.stdout.take() {
        spawn_reader(out, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        spawn_reader(err, tx.clone());
    }
    drop(tx);
    while let Some(line) = rx.recv().await {
        on_line(&line);
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    Ok(status.code().unwrap_or(-1))
}

struct TempGuard(Vec<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// 转录用的临时目录：放在最终字幕文件所在的文件夹里（和输出同盘），
/// 不放在系统 Temp 里。里面放转 16k 的 wav 和 whisper 的输出文件；
/// 任务结束（成功、失败或取消）时由 TempGuard 整个删掉。
/// 这样 whisper 的 srt 可以直接重命名为最终字幕，不用跨盘复制，
/// 也不会在 Temp 里留下 wav/srt。
fn transcribe_tmpdir(anchor: &Path, fallback_tmp: &Path) -> PathBuf {
    let name = format!(".ytw-tmp-{}", uuid::Uuid::new_v4().simple());
    match anchor.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join(name),
        None => fallback_tmp.join(name),
    }
}

fn move_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    if src == dst {
        return Ok(());
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst)
        .map_err(|e| format!("复制文件失败 ({} -> {}): {e}", src.display(), dst.display()))?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

#[cfg(windows)]
pub fn to_short_path(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    extern "system" {
        fn GetShortPathNameW(
            lpszLongPath: *const u16,
            lpszShortPath: *mut u16,
            cchBuffer: u32,
        ) -> u32;
    }

    if !path.exists() {
        if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            let short_parent = to_short_path(parent);
            return short_parent.join(file_name);
        }
        return path.to_path_buf();
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);

    let len = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if len == 0 {
        return path.to_path_buf();
    }
    let mut buf = vec![0u16; len as usize];
    let res = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), len) };
    if res == 0 || res >= len {
        return path.to_path_buf();
    }
    PathBuf::from(OsString::from_wide(&buf[..res as usize]))
}

#[cfg(not(windows))]
pub fn to_short_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn sanitize_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            // 半角与全角 Windows 非法文件名字符（以及 yt-dlp --windows-filenames 转换所得的全角符号）
            '⧸' | '／' | '＼' | '\\' | '/' | '|' | '｜' | '?' | '？' | '*' | '＊' | '<' | '＜' | '>' | '＞' | '"' | '＂' | '”' | '“' | ':' | '：' => out.push('-'),
            c if (c as u32) < 0x20 => out.push('-'),
            _ => out.push(ch),
        }
    }
    let joined = out.split_whitespace().collect::<Vec<_>>().join(" ");
    joined
        .trim_end_matches(['.', ' '])
        .to_string()
}

/// 清洗目录名与文件名（yt-dlp 会把标题中的 / 替换成 ⧸ 等非法字符）
fn sanitize_output_path(dir: &Path, file: &Path) -> (PathBuf, PathBuf) {
    let mut dir_out = dir.to_path_buf();
    let mut file_out = file.to_path_buf();
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str())) {
        let clean = sanitize_name(name);
        if clean != name {
            let target = parent.join(&clean);
            if !target.exists() && std::fs::rename(dir, &target).is_ok() {
                dir_out = target;
                if let Ok(rel) = file.strip_prefix(dir) {
                    file_out = dir_out.join(rel);
                }
            }
        }
    }
    if let (Some(parent), Some(name)) = (
        file_out.parent(),
        file_out.file_name().and_then(|n| n.to_str()),
    ) {
        let clean = sanitize_name(name);
        if clean != name {
            let target = parent.join(&clean);
            if !target.exists() && std::fs::rename(&file_out, &target).is_ok() {
                file_out = target;
            }
        }
    }
    (dir_out, file_out)
}

fn prepare_cookie_file(app: &AppHandle, settings: &Settings) -> Option<PathBuf> {
    if !settings.cookies_file.is_empty() {
        let p = PathBuf::from(&settings.cookies_file);
        if p.exists() {
            return Some(p);
        }
    }
    if !settings.use_embedded_cookies {
        return None;
    }
    let webview = app.get_webview("yt-browser")?;
    match cookies::read_youtube_cookies(&webview) {
        Ok(list) if !list.is_empty() => {
            let tmp_dir = tools::app_tmp_dir(app);
            std::fs::create_dir_all(&tmp_dir).ok()?;
            let path = tmp_dir.join(format!("ytw-{}.txt", uuid::Uuid::new_v4().simple()));
            std::fs::write(&path, cookies::to_netscape(&list)).ok()?;
            if std::env::var("YTW_DEBUG_COOKIES").as_deref() == Ok("1") {
                let _ = std::fs::copy(&path, tmp_dir.join("ytw-cookies-debug.txt"));
            }
            Some(path)
        }
        _ => None,
    }
}

/// 读取 Windows 系统代理（IE/Edge 设置），让 yt-dlp 与内置浏览器走同一条网络路径。
/// 带 Cookie 下载时 yt-dlp 需要联网获取 EJS 签名求解脚本，直连 GitHub 常常失败。
fn system_proxy() -> Option<String> {
    crate::net::system_proxy()
}

/// 带 Cookie 下载需要执行 YouTube 的 n 签名挑战，必须有 JS 运行时 + EJS 求解脚本。
/// 优先 deno（脚本从 GitHub 拉取），没有 deno 时退回 node（脚本走 npm 包）。
fn js_solver_args() -> &'static [String] {
    static CACHE: OnceLock<Vec<String>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut v: Vec<String> = Vec::new();
        if which::which("deno").is_ok() {
            v.extend(["--js-runtimes", "deno", "--remote-components", "ejs:github"].map(String::from));
        } else if which::which("node").is_ok() {
            v.extend(
                ["--no-js-runtimes", "--js-runtimes", "node", "--remote-components", "ejs:npm"]
                    .map(String::from),
            );
        } else {
            // 交给 yt-dlp 报错，同时给用户可读的提示
            v.extend(["--remote-components", "ejs:github"].map(String::from));
        }
        v
    })
}

fn backend_label(backend: &str) -> &'static str {
    match backend {
        "cuda" => "NVIDIA CUDA",
        "vulkan" => "AMD/Intel Vulkan",
        _ => "CPU",
    }
}

/// 依据设置与硬件挑选 whisper 可执行文件；未安装对应加速版时回退 CPU
fn whisper_backend(app: &AppHandle, settings: &Settings) -> (String, PathBuf) {
    let order: Vec<&str> = match settings.compute.as_str() {
        "cpu" => vec!["cpu"],
        _ => match crate::hardware::system().recommended.as_str() {
            "cuda" => vec!["cuda", "vulkan", "cpu"],
            "vulkan" => vec!["vulkan", "cuda", "cpu"],
            _ => vec!["cpu"],
        },
    };
    for b in order {
        let id = match b {
            "cuda" => "whisper-cuda",
            "vulkan" => "whisper-vulkan",
            _ => "whisper",
        };
        let local = tools::whisper_dir_for(app, b).join("whisper-cli.exe");
        if local.exists() {
            return (b.to_string(), local);
        }
        if b == "cpu" {
            if let Some(p) = tools::resolve_exe(app, id) {
                return ("cpu".into(), p);
            }
        }
    }
    ("cpu".into(), PathBuf::from("whisper-cli"))
}

fn parse_download_line(line: &str) -> Option<(f64, String, String)> {
    let idx = line.find("[download]")?;
    let rest = &line[idx + 10..];
    let pct_pos = rest.find('%')?;
    let pct = rest[..pct_pos].trim().parse::<f64>().ok()?;
    let speed = rest
        .find(" at ")
        .map(|i| rest[i + 4..].split_whitespace().next().unwrap_or("").to_string())
        .unwrap_or_default();
    let eta = rest
        .find("ETA ")
        .map(|i| rest[i + 4..].trim().to_string())
        .unwrap_or_default();
    Some((pct, speed, eta))
}

fn parse_whisper_progress(line: &str) -> Option<f64> {
    let idx = line.find("progress =")?;
    let rest = line[idx + 10..].trim();
    let pct_pos = rest.find('%')?;
    rest[..pct_pos].trim().parse::<f64>().ok()
}

/// 检查 RIFF/WAVE 头是否为 whisper.cpp 直接可用的 16kHz / 单声道 / PCM16 WAV。
pub(crate) fn is_whisper_ready_wav(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut header = [0u8; 12];
    if f.read_exact(&mut header).is_err() {
        return false;
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return false;
    }
    let mut fmt_ok = false;
    let mut has_data = false;
    for _ in 0..64 {
        let mut chunk_hdr = [0u8; 8];
        if f.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let id = &chunk_hdr[0..4];
        let size = u32::from_le_bytes([chunk_hdr[4], chunk_hdr[5], chunk_hdr[6], chunk_hdr[7]]);
        if id == b"fmt " {
            if size < 16 {
                return false;
            }
            let mut fmt = [0u8; 16];
            if f.read_exact(&mut fmt).is_err() {
                return false;
            }
            let audio_format = u16::from_le_bytes([fmt[0], fmt[1]]);
            let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
            let sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            let bits_per_sample = u16::from_le_bytes([fmt[14], fmt[15]]);
            if audio_format != 1 || channels != 1 || sample_rate != 16_000 || bits_per_sample != 16
            {
                return false;
            }
            fmt_ok = true;
            let rem = (size - 16) as i64 + (size & 1) as i64;
            if rem > 0 && f.seek(SeekFrom::Current(rem)).is_err() {
                return false;
            }
        } else if id == b"data" {
            let Ok(data_start) = f.stream_position() else {
                return false;
            };
            let data_valid = size > 0
                && size != u32::MAX
                && data_start
                    .checked_add(size as u64)
                    .is_some_and(|end| end <= file_len);
            if !data_valid {
                return false;
            }
            has_data = true;
            if fmt_ok {
                return true;
            }
            let skip = size as i64 + (size & 1) as i64;
            if f.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        } else {
            let skip = size as i64 + (size & 1) as i64;
            if f.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        }
    }
    fmt_ok && has_data
}

/// 生成 16k 单声道 wav，供 whisper.cpp 使用（输入已是 16kHz 单声道 PCM16 WAV 时直接复用）。
async fn to_wav(app: &AppHandle, task_id: &str, ffmpeg: &Path, input: &Path, out: &Path) -> Result<(), String> {
    let is_wav = input
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false);
    if is_wav && is_whisper_ready_wav(input) {
        if input != out {
            let _ = std::fs::remove_file(out);
            if std::fs::hard_link(input, out).is_err() {
                std::fs::copy(input, out)
                    .map_err(|e| format!("复制 WAV 文件失败: {e}"))?;
            }
        }
        patch(app, task_id, |t| {
            push_log(t, "输入已是 16kHz 单声道 PCM16 WAV，跳过 ffmpeg 转码");
        });
        return Ok(());
    }
    let args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().to_string(),
        "-vn".into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        "16000".into(),
        "-c:a".into(),
        "pcm_s16le".into(),
        out.to_string_lossy().to_string(),
    ];
    let code = run_process(app, task_id, ffmpeg, &args, None, |_| {}).await?;
    if code != 0 {
        return Err(format!("ffmpeg 音频转换失败（退出码 {code}）"));
    }
    Ok(())
}

pub(crate) struct WhisperOutput {
    pub srt_path: PathBuf,
    pub json_path: Option<PathBuf>,
}

fn build_whisper_args(
    short_model: &Path,
    short_wav: &Path,
    output_prefix: &str,
    language: &str,
    cpu_only: bool,
    word_timestamps: bool,
    caps: &tools::WhisperCaps,
    max_context: i32,
) -> Vec<String> {
    let mut args = vec![
        "-m".to_string(),
        short_model.to_string_lossy().to_string(),
        "-f".to_string(),
        short_wav.to_string_lossy().to_string(),
        "-osrt".to_string(),
    ];
    if word_timestamps {
        args.push("-ojf".to_string());
    }
    args.extend([
        "-of".to_string(),
        output_prefix.to_string(),
        "-pp".to_string(),
        "-t".to_string(),
        if cpu_only {
            // Cap CPU threads to avoid P/E-core barrier thrashing on hybrid CPUs (e.g. i5-13600KF 6P+8E)
            std::thread::available_parallelism()
                .map(|v| v.get().min(6))
                .unwrap_or(4)
                .to_string()
        } else {
            // GPU (CUDA / Vulkan) only needs a small host thread pool
            "4".to_string()
        },
    ]);
    if cpu_only {
        args.push("-ng".into());
    }
    if !language.is_empty() && language != "auto" {
        args.push("-l".into());
        args.push(language.to_string());
    }
    if max_context >= 0 && caps.max_context {
        args.push("--max-context".into());
        args.push(max_context.to_string());
    }
    args
}

async fn run_whisper(
    app: &AppHandle,
    task_id: &str,
    whisper: &Path,
    model: &Path,
    wav: &Path,
    language: &str,
    base_progress: f64,
    span: f64,
    cpu_only: bool,
    word_timestamps: bool,
    max_context: i32,
) -> Result<WhisperOutput, String> {
    let sem = {
        let state = app.state::<AppState>();
        Arc::clone(&state.transcribe_sem)
    };
    if sem.available_permits() == 0 {
        patch(app, task_id, |t| {
            t.message = "排队等待转录…".into();
        });
    }
    let Some(_transcribe_permit) = acquire_permit_or_cancel(app, task_id, &sem).await else {
        return Err("任务已取消".into());
    };

    let prefix = wav.with_extension("");
    let short_whisper = to_short_path(whisper);
    let short_model = to_short_path(model);
    let probe_path = short_whisper.clone();
    let caps = tokio::task::spawn_blocking(move || tools::probe_whisper_capabilities(&probe_path))
        .await
        .unwrap_or_default();
    let mc_active = max_context >= 0 && caps.max_context;
    patch(app, task_id, |t| {
        push_log(
            t,
            &format!(
                "ASR 参数: max_context={}",
                if mc_active {
                    max_context.to_string()
                } else {
                    "default(-1)".to_string()
                }
            ),
        );
    });
    if let Some(out) = crate::whisper_server::transcribe_via_server(
        app,
        task_id,
        whisper,
        model,
        wav,
        language,
        cpu_only,
        word_timestamps,
        max_context,
    )
    .await?
    {
        patch(app, task_id, |t| {
            t.progress = (base_progress + span).min(99.0);
            t.message = "Whisper 转录完成".into();
            push_log(t, "已通过 whisper-server sidecar 完成转录");
        });
        return Ok(out);
    }
    // 使用 tmpdir 作为 cwd 并传入相对文件名 audio.wav / -of audio，
    // 规避 HDD（D:/E:）禁用 8.3 短文件名时中文/长路径导致的输出异常。
    let (cwd, wav_arg, of_arg) = match (
        wav.parent().filter(|p| !p.as_os_str().is_empty()),
        wav.file_name(),
        wav.file_stem().and_then(|s| s.to_str()),
    ) {
        (Some(dir), Some(fname), Some(stem)) => {
            (Some(dir), PathBuf::from(fname), stem.to_string())
        }
        _ => {
            let short_wav = to_short_path(wav);
            let short_prefix = to_short_path(&prefix);
            (None, short_wav, short_prefix.to_string_lossy().to_string())
        }
    };
    let args = build_whisper_args(
        &short_model,
        &wav_arg,
        &of_arg,
        language,
        cpu_only,
        word_timestamps,
        &caps,
        max_context,
    );
    let mut last_emit = 0f64;
    let code = run_process(app, task_id, &short_whisper, &args, cwd, |line| {
        if let Some(pct) = parse_whisper_progress(line) {
            if pct - last_emit >= 0.8 {
                last_emit = pct;
                let overall = base_progress + span * pct / 100.0;
                patch(app, task_id, |t| {
                    t.progress = overall.min(99.0);
                    t.message = format!("Whisper 转录中 {:.0}%", pct);
                });
            }
        } else if line.contains("error") || line.contains("failed") {
            patch(app, task_id, |t| push_log(t, line));
        }
    })
    .await?;
    if is_canceled(app, task_id) {
        return Err("任务已取消".into());
    }
    if code != 0 {
        return Err(format!("whisper.cpp 转录失败（退出码 {code}）"));
    }
    let srt = prefix.with_extension("srt");
    let json = prefix.with_extension("json");
    if srt.exists() {
        let actual_json = if word_timestamps && json.exists() {
            Some(json)
        } else {
            None
        };
        Ok(WhisperOutput {
            srt_path: srt,
            json_path: actual_json,
        })
    } else {
        Err("未生成 SRT 字幕文件".into())
    }
}

pub fn start_download(app: AppHandle, url: String, opts: DownloadOptions) -> Result<Task, String> {
    let url = url.trim().to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("无效的链接".into());
    }
    let settings = {
        let state = app.state::<AppState>();
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        s
    };
    validate_output_dir(&settings.output_dir)?;
    {
        let state = app.state::<AppState>();
        let mut active = state.active_urls.lock().unwrap_or_else(|e| e.into_inner());
        if !active.insert(url.clone()) {
            return Err("该链接已在下载队列中，请勿重复提交".into());
        }
    }
    let url_guard = ActiveUrlGuard {
        app: app.clone(),
        url: url.clone(),
    };
    let id = uid();
    let mut task = Task::new(id.clone(), "download");
    task.url = Some(url.clone());
    task.title = url.clone();
    task.extract_mp3 = opts.extract_mp3.unwrap_or(settings.extract_mp3);
    task.transcribe = opts.transcribe.unwrap_or(settings.transcribe);
    task.quality = Some(opts.quality.clone().unwrap_or_else(|| settings.quality.clone()));
    task.model = Some(opts.model.clone().unwrap_or_else(|| settings.model.clone()));
    task.language = Some(settings.language.clone());
    task.max_context = Some(settings.max_context);
    task.open_folder = Some(settings.open_folder);
    let snapshot = task.clone();
    {
        let state = app.state::<AppState>();
        state.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), task);
    }
    let _ = app.emit("task-updated", snapshot.clone());
    save_tasks(&app);
    tauri::async_runtime::spawn(async move {
        let _url_guard = url_guard;
        if let Err(e) = do_download(&app, &id, &url, &opts).await {
            if is_canceled(&app, &id) {
                patch(&app, &id, |t| {
                    if t.stage != "paused" {
                        t.stage = "canceled".into();
                        t.message = "已取消".into();
                    }
                });
            } else {
                patch(&app, &id, |t| {
                    t.stage = "error".into();
                    t.error = Some(e.clone());
                    t.message = e;
                });
            }
        }
        remove_cancel_notifier(&app, &id);
    });
    Ok(snapshot)
}

async fn do_download(app: &AppHandle, task_id: &str, url: &str, opts: &DownloadOptions) -> Result<(), String> {
    if is_canceled(app, task_id) {
        return Ok(());
    }
    let (settings, task_language, task_max_context, task_open_folder) = {
        let state = app.state::<AppState>();
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let t = state.tasks.lock().unwrap_or_else(|e| e.into_inner()).get(task_id).cloned();
        (
            s,
            t.as_ref().and_then(|x| x.language.clone()),
            t.as_ref().and_then(|x| x.max_context),
            t.as_ref().and_then(|x| x.open_folder),
        )
    };
    let out_dir = validate_output_dir(&settings.output_dir)?;
    let extract_mp3 = opts.extract_mp3.unwrap_or(settings.extract_mp3);
    let transcribe = opts.transcribe.unwrap_or(settings.transcribe);
    let language = task_language.unwrap_or_else(|| settings.language.clone());
    let max_context = task_max_context.unwrap_or(settings.max_context);
    let open_folder = task_open_folder.unwrap_or(settings.open_folder);

    let ytdlp = tools::resolve_exe(app, "yt-dlp")
        .ok_or_else(|| "未找到 yt-dlp，请先在「工具链」页面一键安装".to_string())?;

    std::fs::create_dir_all(&out_dir).map_err(|e| format!("创建输出目录失败: {e}"))?;
    let app_tmp = tools::app_tmp_dir(app);
    std::fs::create_dir_all(&app_tmp).map_err(|e| format!("创建临时目录失败: {e}"))?;
    // Windows 单条路径上限 260 字符，标题过长时 yt-dlp 会在创建目录/文件时报
    // "[Errno 22] Invalid argument"。按输出目录长度动态截断标题，并附加视频 ID 防重名。
    let out_len = out_dir.to_string_lossy().chars().count();
    let per = (200usize.saturating_sub(out_len) / 2).clamp(24, 100);
    let out_template = out_dir
        .join(format!("%(title).{per}B [%(id)s]"))
        .join(format!("%(title).{per}B [%(id)s].%(ext)s"));
    let path_file = app_tmp.join(format!("ytw-path-{}.txt", uuid::Uuid::new_v4().simple()));
    let mut guards = vec![path_file.clone()];

    let cookie_file = prepare_cookie_file(app, &settings);
    if let Some(p) = &cookie_file {
        guards.push(p.clone());
    }
    let _guard = TempGuard(guards);

    let download_sem = {
        let state = app.state::<AppState>();
        Arc::clone(&state.download_sem)
    };
    if download_sem.available_permits() == 0 {
        patch(app, task_id, |t| {
            t.message = "排队等待下载…".into();
        });
    }
    let Some(download_permit) = acquire_permit_or_cancel(app, task_id, &download_sem).await else {
        return Ok(());
    };

    patch(app, task_id, |t| {
        t.stage = "downloading".into();
        t.message = "正在解析并下载…".into();
        if t.download_started_at.is_none() {
            t.download_started_at = Some(now_ms());
        }
        push_log(
            t,
            if cookie_file.is_some() {
                "已复用内置浏览器 YouTube 会话 Cookie"
            } else {
                "未使用 Cookie（仅能下载公开视频）"
            },
        );
    });

    let quality = opts.quality.as_deref().unwrap_or(&settings.quality);
    let fmt = if quality == "best" {
        "bv*+ba/b".to_string()
    } else {
        format!("bv*[height<={}]+ba/b", quality)
    };

    // 必须使用登录 Cookie：匿名请求会触发 YouTube 风控甚至封 IP。
    let mut args: Vec<String> = vec![
        "--newline".into(),
        "--no-playlist".into(),
        "--no-mtime".into(),
        "--windows-filenames".into(),
        "--concurrent-fragments".into(),
        "4".into(),
        "--socket-timeout".into(),
        "20".into(),
        "--retries".into(),
        "5".into(),
        "--fragment-retries".into(),
        "5".into(),
        "--retry-sleep".into(),
        "1".into(),
        "-f".into(),
        fmt.clone(),
        "--merge-output-format".into(),
        "mp4".into(),
        "-o".into(),
        out_template.to_string_lossy().to_string(),
        // 先写目标路径：已下载过（无移动）时也能拿到文件位置
        "--print-to-file".into(),
        "%(filename)s".into(),
        path_file.to_string_lossy().to_string(),
        "--print-to-file".into(),
        "after_move:filepath".into(),
        path_file.to_string_lossy().to_string(),
    ];
    args.extend(js_solver_args().iter().cloned());
    if let Some(proxy) = system_proxy() {
        args.push("--proxy".into());
        args.push(proxy.clone());
        patch(app, task_id, |t| {
            push_log(t, &format!("已检测到系统代理，yt-dlp 走 {proxy}"));
        });
    } else {
        patch(app, task_id, |t| {
            push_log(t, "未检测到系统代理，yt-dlp 直连（若开启 TUN 模式仍可正常联网）");
        });
    }
    if let Some(p) = cookie_file.as_deref() {
        args.push("--cookies".into());
        args.push(p.to_string_lossy().to_string());
    }
    args.push(url.to_string());

    // yt-dlp 的 HttpFD 只重试 TransportError / HTTP 5xx 等错误；下载中途
    // 套接字抛出的 OSError（如 [Errno 22] Invalid argument）会直接导致
    // 整个下载失败（退出码 120）。这类错误大多是网络/代理的瞬间中断，
    // 而 yt-dlp 支持断点续传（.part 文件），所以在应用层重试几次，
    // 每次失败后等待几秒再继续，未完成的部分会接着下，不会从头重下。
    const MAX_ATTEMPTS: usize = 3;
    let download_clock = Instant::now();
    let mut code = -1;
    let mut tail = String::new();
    let mut attempt = 0;
    while attempt < MAX_ATTEMPTS {
        attempt += 1;
        let mut last_emit = 0f64;
        let mut recent: Vec<String> = Vec::new();
        // Python 解释器退出时往已关闭的 stdout 刷缓存会打印一行无害的
        // "Exception ignored while flushing sys.stdout"（及随后的一行
        // OSError），它不是下载失败的原因，不收入任务日志，免得误导用户。
        let mut skip_flush_noise = false;
        code = run_process(app, task_id, &ytdlp, &args, None, |line| {
            if let Some((pct, speed, eta)) = parse_download_line(line) {
                if pct - last_emit >= 0.5 || pct >= 100.0 {
                    last_emit = pct;
                    patch(app, task_id, |t| {
                        t.progress = (pct * 0.7).min(70.0);
                        t.speed = speed.clone();
                        t.eta = eta.clone();
                        t.message = format!("下载中 {pct:.1}%");
                    });
                }
            } else {
                if line.starts_with("Exception ignored while flushing sys.stdout") {
                    skip_flush_noise = true;
                    return;
                }
                if skip_flush_noise {
                    skip_flush_noise = false;
                    if line.trim_start().starts_with("OSError:") {
                        return;
                    }
                }
                patch(app, task_id, |t| push_log(t, line));
                recent.push(line.to_string());
                if recent.len() > 40 {
                    recent.remove(0);
                }
            }
        })
        .await?;
        if is_canceled(app, task_id) {
            return Ok(());
        }
        if code == 0 {
            break;
        }
        let errors: Vec<String> = recent
            .iter()
            .filter(|l| l.to_ascii_lowercase().contains("error"))
            .cloned()
            .collect();
        let picked: Vec<String> = if errors.is_empty() {
            recent.iter().rev().take(2).cloned().collect()
        } else {
            errors.iter().rev().take(2).cloned().collect()
        };
        tail = picked.into_iter().rev().collect::<Vec<_>>().join(" | ");
        if attempt < MAX_ATTEMPTS {
            let wait_secs = if attempt == 1 { 5 } else { 15 };
            patch(app, task_id, |t| {
                t.message = format!("下载中断（退出码 {code}），{wait_secs} 秒后重试（第 {attempt}/{MAX_ATTEMPTS} 次）…");
                push_log(
                    t,
                    &format!("下载中断，{wait_secs} 秒后自动重试（第 {attempt}/{MAX_ATTEMPTS} 次），已下载的部分会断点续传"),
                );
            });
            if sleep_or_cancel(app, task_id, Duration::from_secs(wait_secs)).await {
                return Ok(());
            }
        }
    }
    // 尽早释放下载并发许可，允许下一个下载与当前转录并行流水线作业
    drop(download_permit);

    if code != 0 {
        let hint = if tail.contains("Errno 22") || tail.contains("Invalid argument") {
            "；也可能是 Windows 路径过长或文件名非法，可尝试缩短输出目录"
        } else {
            ""
        };
        if tail.is_empty() {
            return Err(format!(
                "yt-dlp 退出码 {code}（已重试 {MAX_ATTEMPTS} 次），请检查链接/网络/登录态；输出目录：{}{hint}",
                out_dir.display()
            ));
        }
        return Err(format!(
            "yt-dlp 退出码 {code}：{tail}（已重试 {MAX_ATTEMPTS} 次；输出目录：{}；可能是网络临时中断，可稍后重试或检查代理{hint}）",
            out_dir.display()
        ));
    }

    patch(app, task_id, |t| {
        t.download_seconds = Some(download_clock.elapsed().as_secs_f64());
    });

    let raw_path = std::fs::read_to_string(&path_file)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .last()
        .ok_or_else(|| "未获取到下载文件路径".to_string())?;
    let mut file = PathBuf::from(&raw_path);
    if !file.exists() {
        return Err("下载完成但文件不存在".into());
    }
    let dir = file.parent().map(|p| p.to_path_buf()).unwrap_or(out_dir.clone());
    let (_, cleaned) = sanitize_output_path(&dir, &file);
    file = cleaned;
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video")
        .to_string();
    let file_size = std::fs::metadata(&file).ok().map(|m| m.len());
    patch(app, task_id, |t| {
        t.file_path = Some(file.to_string_lossy().to_string());
        t.title = stem.clone();
        t.file_size = file_size;
        t.progress = 72.0;
        t.message = "视频下载完成".into();
        t.speed.clear();
        t.eta.clear();
    });

    let ffmpeg = tools::resolve_exe(app, "ffmpeg")
        .ok_or_else(|| "未找到 ffmpeg，请先在「工具链」页面一键安装".to_string())?;

    let mut tmpdir_guard: Option<TempGuard> = None;
    let mut prepared_wav: Option<PathBuf> = None;
    if transcribe {
        let tmpdir = transcribe_tmpdir(&file, &app_tmp);
        std::fs::create_dir_all(&tmpdir).map_err(|e| e.to_string())?;
        let wav = tmpdir.join("audio.wav");
        tmpdir_guard = Some(TempGuard(vec![tmpdir]));
        prepared_wav = Some(wav);
    }
    let _tmp_guard = tmpdir_guard;
    let mut wav_ready = false;

    if extract_mp3 {
        let mp3 = file.with_extension("mp3");
        let dual_wav = prepared_wav.as_ref();
        patch(app, task_id, |t| {
            t.stage = "extracting".into();
            t.progress = 74.0;
            t.message = if dual_wav.is_some() {
                "正在提取 MP3 与转录音频…".into()
            } else {
                "正在提取 MP3…".into()
            };
        });
        let mut args = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            file.to_string_lossy().to_string(),
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-q:a".into(),
            "2".into(),
            mp3.to_string_lossy().to_string(),
        ];
        if let Some(wav) = dual_wav {
            // 单次解码原始 MP4 并双路输出 MP3 + 16kHz PCM16 WAV，消除 MP4 -> MP3 -> WAV 二次有损解码
            args.extend([
                "-vn".into(),
                "-ac".into(),
                "1".into(),
                "-ar".into(),
                "16000".into(),
                "-c:a".into(),
                "pcm_s16le".into(),
                wav.to_string_lossy().to_string(),
            ]);
        }
        let audio_clock = Instant::now();
        match run_process(app, task_id, &ffmpeg, &args, None, |_| {}).await {
            Ok(0) => {
                let elapsed = audio_clock.elapsed().as_secs_f64();
                if dual_wav.is_some() {
                    wav_ready = true;
                }
                patch(app, task_id, |t| {
                    t.progress = 77.0;
                    t.audio_seconds = Some(elapsed);
                    push_log(
                        t,
                        &if dual_wav.is_some() {
                            format!("MP3 与 16kHz WAV 已单次提取完成: {}", mp3.display())
                        } else {
                            format!("MP3 已生成: {}", mp3.display())
                        },
                    );
                    t.message = "MP3 提取完成".into();
                });
            }
            Ok(code) => patch(app, task_id, |t| {
                push_log(t, &format!("ffmpeg 提取音频失败（退出码 {code}），将跳过或回退单独转换"));
            }),
            Err(e) => patch(app, task_id, |t| push_log(t, &e)),
        }
    }
    if is_canceled(app, task_id) {
        return Ok(());
    }

    if transcribe {
        let model_id = opts.model.clone().unwrap_or_else(|| settings.model.clone());
        let model = match tools::model_path(app, &model_id) {
            Some(p) if p.exists() => p,
            _ if settings.auto_download_model => {
                patch(app, task_id, |t| {
                    t.stage = "extracting".into();
                    t.message = format!("正在下载 Whisper 模型 {model_id}…");
                });
                tools::ensure_model(app, &model_id)
                    .await
                    .map_err(|e| format!("模型准备失败: {e}"))?
            }
            _ => return Err(format!("Whisper 模型 {model_id} 未安装")),
        };
        let wav = prepared_wav.ok_or_else(|| "内部错误：缺少临时 WAV 路径".to_string())?;
        if !wav_ready {
            // 未开启 MP3 提取或双路提取失败时，直接从原始视频转换 WAV（绝不经由 MP3 二次解码）
            to_wav(app, task_id, &ffmpeg, &file, &wav).await?;
            if is_canceled(app, task_id) {
                return Ok(());
            }
        }
        let (backend, whisper) = whisper_backend(app, &settings);
        patch(app, task_id, |t| {
            t.stage = "transcribing".into();
            t.progress = 80.0;
            t.model = Some(model_id.clone());
            t.message = format!("正在转录音频（{}）…", backend_label(&backend));
            push_log(t, &format!("转录后端: {}", backend_label(&backend)));
        });
        let transcribe_clock = Instant::now();
        let whisper_out = run_whisper(
            app,
            task_id,
            &whisper,
            &model,
            &wav,
            &language,
            80.0,
            19.0,
            backend == "cpu",
            true,
            max_context,
        )
        .await?;
        let transcribe_secs = transcribe_clock.elapsed().as_secs_f64();
        patch(app, task_id, |t| {
            t.transcribe_seconds = Some(transcribe_secs);
        });
        let final_srt = file.with_file_name(format!("{stem}.srt"));
        move_or_copy(&whisper_out.srt_path, &final_srt)?;
        let mut words_path_str = None;
        if let Some(ref json_path) = whisper_out.json_path {
            let final_words = file.with_file_name(format!("{stem}.words.json"));
            move_or_copy(json_path, &final_words)?;
            words_path_str = Some(final_words.to_string_lossy().to_string());
        }
        patch(app, task_id, |t| {
            t.srt_path = Some(final_srt.to_string_lossy().to_string());
            t.words_json_path = words_path_str;
            push_log(t, &format!("字幕已生成: {}", final_srt.display()));
        });
    }
    if is_canceled(app, task_id) {
        return Ok(());
    }

    let final_dir = file.parent().map(|p| p.to_path_buf());
    patch(app, task_id, |t| {
        t.stage = "done".into();
        t.progress = 100.0;
        t.message = "全部完成".into();
    });
    if open_folder {
        if let Some(dir) = final_dir {
            let mut clean = dir.to_string_lossy().to_string().replace('/', "\\");
            while clean.ends_with('\\') && clean.len() > 3 {
                clean.pop();
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("explorer")
                    .raw_arg(format!("\"{clean}\""))
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
        }
    }
    Ok(())
}

pub fn start_transcribe(app: AppHandle, paths: Vec<String>, opts: TranscribeOptions) -> Result<Vec<Task>, String> {
    if paths.is_empty() {
        return Err("请先选择媒体文件".into());
    }
    let settings = {
        let state = app.state::<AppState>();
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        s
    };
    let needs_fallback_tmp = paths.iter().any(|p| {
        let path = Path::new(p);
        path.exists()
            && path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .is_none()
    });
    if needs_fallback_tmp {
        validate_output_dir(&settings.output_dir)?;
    }
    let mut created = Vec::new();
    for p in paths {
        let path = PathBuf::from(&p);
        if !path.exists() {
            continue;
        }
        let id = uid();
        let mut task = Task::new(id.clone(), "transcribe");
        task.title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("media")
            .to_string();
        task.file_path = Some(path.to_string_lossy().to_string());
        task.file_size = std::fs::metadata(&path).ok().map(|m| m.len());
        task.word_timestamps = opts.word_timestamps.unwrap_or(true);
        task.model = Some(opts.model.clone().unwrap_or_else(|| settings.model.clone()));
        task.language = Some(opts.language.clone().unwrap_or_else(|| settings.language.clone()));
        task.max_context = Some(opts.max_context.unwrap_or(settings.max_context));
        task.open_folder = Some(opts.open_folder.unwrap_or(settings.open_folder));
        let snapshot = task.clone();
        {
            let state = app.state::<AppState>();
            state.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), task);
        }
        let _ = app.emit("task-updated", snapshot.clone());
        created.push(snapshot);
        let app2 = app.clone();
        let opts2 = opts.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = do_transcribe(&app2, &id, &path, &opts2).await {
                if is_canceled(&app2, &id) {
                    patch(&app2, &id, |t| {
                        t.stage = "canceled".into();
                        t.message = "已取消".into();
                    });
                } else {
                    patch(&app2, &id, |t| {
                        t.stage = "error".into();
                        t.error = Some(e.clone());
                        t.message = e;
                    });
                }
            }
            remove_cancel_notifier(&app2, &id);
        });
    }
    save_tasks(&app);
    Ok(created)
}

async fn do_transcribe(
    app: &AppHandle,
    task_id: &str,
    input: &Path,
    opts: &TranscribeOptions,
) -> Result<(), String> {
    if is_canceled(app, task_id) {
        return Ok(());
    }
    let settings = {
        let state = app.state::<AppState>();
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        s
    };
    let ffmpeg = tools::resolve_exe(app, "ffmpeg")
        .ok_or_else(|| "未找到 ffmpeg，请先在「工具链」页面一键安装".to_string())?;
    let (backend, whisper) = whisper_backend(app, &settings);
    let model_id = opts.model.clone().unwrap_or(settings.model);
    let model = match tools::model_path(app, &model_id) {
        Some(p) if p.exists() => p,
        _ if settings.auto_download_model => {
            patch(app, task_id, |t| {
                t.stage = "preparing".into();
                t.message = format!("正在下载 Whisper 模型 {model_id}…");
            });
            tools::ensure_model(app, &model_id)
                .await
                .map_err(|e| format!("模型准备失败: {e}"))?
        }
        _ => return Err(format!("Whisper 模型 {model_id} 未安装")),
    };
    let language = opts
        .language
        .clone()
        .unwrap_or_else(|| settings.language.clone());
    let app_tmp = tools::app_tmp_dir(app);
    let tmpdir = transcribe_tmpdir(input, &app_tmp);
    std::fs::create_dir_all(&tmpdir).map_err(|e| e.to_string())?;
    let _tmp_guard = TempGuard(vec![tmpdir.clone()]);
    let wav = tmpdir.join("audio.wav");
    patch(app, task_id, |t| {
        t.stage = "extracting".into();
        t.progress = 5.0;
        t.message = "正在解析音频…".into();
        t.model = Some(model_id.clone());
    });
    let audio_clock = Instant::now();
    to_wav(app, task_id, &ffmpeg, input, &wav).await?;
    let audio_secs = audio_clock.elapsed().as_secs_f64();
    patch(app, task_id, |t| {
        t.audio_seconds = Some(audio_secs);
    });
    if is_canceled(app, task_id) {
        return Ok(());
    }
    patch(app, task_id, |t| {
        t.stage = "transcribing".into();
        t.progress = 12.0;
        t.message = format!("Whisper 转录中（{}）…", backend_label(&backend));
        push_log(t, &format!("转录后端: {}", backend_label(&backend)));
    });
    let transcribe_clock = Instant::now();
    let whisper_out = run_whisper(
        app,
        task_id,
        &whisper,
        &model,
        &wav,
        &language,
        12.0,
        87.0,
        backend == "cpu",
        opts.word_timestamps.unwrap_or(true),
        opts.max_context.unwrap_or(settings.max_context),
    )
    .await?;
    let transcribe_secs = transcribe_clock.elapsed().as_secs_f64();
    patch(app, task_id, |t| {
        t.transcribe_seconds = Some(transcribe_secs);
    });
    if is_canceled(app, task_id) {
        return Ok(());
    }
    let final_srt = input.with_extension("srt");
    move_or_copy(&whisper_out.srt_path, &final_srt)?;
    let mut words_path_str = None;
    if let Some(ref json_path) = whisper_out.json_path {
        let final_words = input.with_extension("words.json");
        move_or_copy(json_path, &final_words)?;
        words_path_str = Some(final_words.to_string_lossy().to_string());
    }
    patch(app, task_id, |t| {
        t.stage = "done".into();
        t.progress = 100.0;
        t.srt_path = Some(final_srt.to_string_lossy().to_string());
        t.words_json_path = words_path_str;
        t.message = "转录完成".into();
        push_log(t, &format!("字幕已生成: {}", final_srt.display()));
    });
    if opts.open_folder.unwrap_or(settings.open_folder) {
        if let Some(dir) = input.parent() {
            let mut clean = dir.to_string_lossy().to_string().replace('/', "\\");
            while clean.ends_with('\\') && clean.len() > 3 {
                clean.pop();
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("explorer")
                    .raw_arg(format!("\"{clean}\""))
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
        }
    }
    Ok(())
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MediaFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub has_mp3_sibling: bool,
}

const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "wav", "flac", "ogg", "opus", "aac", "mp4", "mov", "webm", "mkv",
];

pub fn scan_folder(folder: &Path) -> Vec<MediaFile> {
    let mut files = Vec::new();
    collect_media(folder, &mut files, 0);
    let mp3_stems: Vec<String> = files
        .iter()
        .filter(|f| f.to_lowercase().ends_with(".mp3"))
        .filter_map(|f| {
            Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
        })
        .collect();
    files
        .into_iter()
        .filter_map(|f| {
            let path = PathBuf::from(&f);
            let name = path.file_name()?.to_str()?.to_string();
            let ext = path.extension()?.to_str()?.to_lowercase();
            let stem = path.file_stem()?.to_str()?.to_lowercase();
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let has_mp3_sibling = mp3_stems.contains(&stem) && ext != "mp3";
            Some(MediaFile {
                path: f,
                name,
                size,
                has_mp3_sibling,
            })
        })
        .collect()
}

fn collect_media(dir: &Path, out: &mut Vec<String>, depth: u32) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_media(&p, out, depth + 1);
        } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            if AUDIO_EXTS.contains(&ext.to_lowercase().as_str()) {
                out.push(p.to_string_lossy().to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcribe_tmpdir_lives_next_to_output() {
        let anchor = std::env::temp_dir()
            .join("title [abc]")
            .join("title [abc].mp4");
        let fallback = std::env::temp_dir().join("fallback_tmp");
        let dir = transcribe_tmpdir(&anchor, &fallback);
        assert_eq!(
            dir.parent().unwrap(),
            std::env::temp_dir().join("title [abc]")
        );
        assert!(dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".ytw-tmp-"));
    }

    #[test]
    fn transcribe_tmpdir_falls_back_without_parent() {
        let fallback = std::env::temp_dir().join("fallback_tmp");
        let dir = transcribe_tmpdir(Path::new("video.mp4"), &fallback);
        assert_eq!(dir.parent().unwrap(), fallback);
    }

    #[test]
    fn temp_guard_removes_dir_and_files() {
        let base =
            std::env::temp_dir().join(format!("ytw-guard-test-{}", uuid::Uuid::new_v4().simple()));
        let dir = base.join(".ytw-tmp-x");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("audio.wav");
        let srt = dir.join("audio.srt");
        std::fs::write(&wav, b"wav").unwrap();
        std::fs::write(&srt, b"srt").unwrap();
        {
            let _g = TempGuard(vec![dir.clone()]);
        }
        assert!(!dir.exists());
        assert!(!wav.exists());
        assert!(!srt.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn temp_guard_removes_plain_files() {
        let f = std::env::temp_dir().join(format!(
            "ytw-guard-file-{}.txt",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&f, b"x").unwrap();
        {
            let _g = TempGuard(vec![f.clone()]);
        }
        assert!(!f.exists());
    }

    #[test]
    fn task_serialization_roundtrip_words_json_path() {
        let mut t = Task::new("test-1".into(), "transcribe");
        t.srt_path = Some("/path/to/test.srt".into());
        t.words_json_path = Some("/path/to/test.words.json".into());

        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"wordsJsonPath\":\"/path/to/test.words.json\""));

        let restored: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.words_json_path.as_deref(),
            Some("/path/to/test.words.json")
        );
    }

    #[test]
    fn task_deserialization_backward_compatible_without_words_json() {
        // 旧版本没有 wordsJsonPath / quality / language / maxContext / openFolder 字段的任务 JSON
        let legacy_json = r#"{
            "id": "legacy-1",
            "kind": "download",
            "title": "Old Task",
            "stage": "done",
            "progress": 100.0,
            "speed": "",
            "eta": "",
            "message": "完成",
            "createdAt": 12345678,
            "extractMp3": false,
            "transcribe": true,
            "log": []
        }"#;

        let task: Task = serde_json::from_str(legacy_json).unwrap();
        assert!(task.words_json_path.is_none());
        assert!(task.quality.is_none());
        assert!(task.language.is_none());
        assert!(task.max_context.is_none());
        assert!(task.open_folder.is_none());
    }

    #[test]
    fn task_retry_fields_roundtrip_preserve_quality_and_zero_max_context() {
        let mut t = Task::new("retry-1".into(), "download");
        t.quality = Some("1080".into());
        t.language = Some("zh".into());
        t.max_context = Some(0);
        t.open_folder = Some(true);

        let json = serde_json::to_string(&t).unwrap();
        let restored: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.quality.as_deref(), Some("1080"));
        assert_eq!(restored.language.as_deref(), Some("zh"));
        assert_eq!(restored.max_context, Some(0));
        assert_eq!(restored.open_folder, Some(true));

        let mut t_neg = Task::new("retry-2".into(), "transcribe");
        t_neg.max_context = Some(-1);
        let restored_neg: Task =
            serde_json::from_str(&serde_json::to_string(&t_neg).unwrap()).unwrap();
        assert_eq!(restored_neg.max_context, Some(-1));
    }

    fn build_wav(audio_format: u16, channels: u16, sample_rate: u32, bits: u16, extra_junk: bool, data_len: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"WAVE");
        if extra_junk {
            body.extend_from_slice(b"JUNK");
            body.extend_from_slice(&5u32.to_le_bytes());
            body.extend_from_slice(&[0u8; 6]); // 5 bytes + 1 pad byte
        }
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * block_align as u32;
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(&audio_format.to_le_bytes());
        body.extend_from_slice(&channels.to_le_bytes());
        body.extend_from_slice(&sample_rate.to_le_bytes());
        body.extend_from_slice(&byte_rate.to_le_bytes());
        body.extend_from_slice(&block_align.to_le_bytes());
        body.extend_from_slice(&bits.to_le_bytes());
        if data_len > 0 {
            body.extend_from_slice(b"data");
            body.extend_from_slice(&data_len.to_le_bytes());
            body.extend(std::iter::repeat(0u8).take(data_len as usize));
        }
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn wav_header_detection_skips_only_16k_mono_pcm16() {
        let tmp = std::env::temp_dir().join(format!("ytw-wav-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let p = tmp.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };

        assert!(is_whisper_ready_wav(&write("ok.wav", &build_wav(1, 1, 16_000, 16, false, 32))));
        assert!(is_whisper_ready_wav(&write("ok_junk.wav", &build_wav(1, 1, 16_000, 16, true, 32))));
        assert!(!is_whisper_ready_wav(&write("stereo.wav", &build_wav(1, 2, 16_000, 16, false, 32))));
        assert!(!is_whisper_ready_wav(&write("rate44k.wav", &build_wav(1, 1, 44_100, 16, false, 32))));
        assert!(!is_whisper_ready_wav(&write("float32.wav", &build_wav(3, 1, 16_000, 32, false, 32))));
        assert!(!is_whisper_ready_wav(&write("empty_data.wav", &build_wav(1, 1, 16_000, 16, false, 0))));
        assert!(!is_whisper_ready_wav(&write("bad.wav", b"not a wav file")));

        let mut streaming = build_wav(1, 1, 16_000, 16, false, 32);
        let data_pos = streaming.windows(4).position(|w| w == b"data").unwrap();
        streaming[data_pos + 4..data_pos + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!is_whisper_ready_wav(&write("streaming_max.wav", &streaming)));

        let mut truncated = build_wav(1, 1, 16_000, 16, false, 32);
        let data_pos = truncated.windows(4).position(|w| w == b"data").unwrap();
        truncated[data_pos + 4..data_pos + 8].copy_from_slice(&64u32.to_le_bytes());
        assert!(!is_whisper_ready_wav(&write("truncated.wav", &truncated)));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_lines_bounded_splits_cr_and_caps_oversized_lines() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut input = Vec::new();
            input.extend_from_slice(b"step 1\rstep 2\r\n");
            input.extend(std::iter::repeat(b'A').take(200));
            input.extend_from_slice(b"\rfinal line\n");
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            read_lines_bounded(std::io::Cursor::new(input), tx, 32).await;
            let mut lines = Vec::new();
            while let Some(line) = rx.recv().await {
                lines.push(line);
            }
            assert_eq!(lines.len(), 4);
            assert_eq!(lines[0], "step 1");
            assert_eq!(lines[1], "step 2");
            assert_eq!(lines[2].len(), 32);
            assert!(lines[2].chars().all(|c| c == 'A'));
            assert_eq!(lines[3], "final line");
        });
    }

    #[test]
    fn validate_output_dir_rejects_empty_and_accepts_configured() {
        assert!(validate_output_dir("").is_err());
        assert!(validate_output_dir("   \t  ").is_err());
        assert_eq!(
            validate_output_dir(r"E:\yt-videos").unwrap(),
            PathBuf::from(r"E:\yt-videos")
        );
    }

    #[test]
    fn sanitize_name_cleans_ytdlp_fullwidth_symbols() {
        let dirty = "Everyday English Conversation Practice ｜ 30 Minutes English Listening：Test？＊＜＞＂＼⧸／ [henIVlCPVIY]";
        let clean = sanitize_name(dirty);
        assert_eq!(
            clean,
            "Everyday English Conversation Practice - 30 Minutes English Listening-Test-------- [henIVlCPVIY]"
        );
        assert!(!clean.contains('｜'));
        assert!(!clean.contains('：'));
        assert!(!clean.contains('？'));
        assert!(!clean.contains('＊'));
        assert!(!clean.contains('＜'));
        assert!(!clean.contains('＞'));
        assert!(!clean.contains('＂'));
        assert!(!clean.contains('＼'));
        assert!(!clean.contains('⧸'));
        assert!(!clean.contains('／'));
    }

    #[cfg(windows)]
    #[test]
    fn to_short_path_works_with_existing_and_nonexisting() {
        let temp = std::env::temp_dir();
        let short_temp = to_short_path(&temp);
        assert!(short_temp.exists());

        let non_existing = temp.join("sub_dir_test_non_existing").join("audio.wav");
        let short_non_existing = to_short_path(&non_existing);
        assert_eq!(
            short_non_existing.file_name().unwrap(),
            "audio.wav"
        );
    }

    #[test]
    fn build_whisper_args_respects_word_timestamps_flag() {
        let caps = tools::WhisperCaps::default();
        let with_words = build_whisper_args(
            Path::new("model.bin"),
            Path::new("audio.wav"),
            "out",
            "en",
            false,
            true,
            &caps,
            -1,
        );
        assert!(with_words.contains(&"-osrt".to_string()));
        assert!(with_words.contains(&"-ojf".to_string()));

        let srt_only = build_whisper_args(
            Path::new("model.bin"),
            Path::new("audio.wav"),
            "out",
            "en",
            true,
            false,
            &caps,
            -1,
        );
        assert!(srt_only.contains(&"-osrt".to_string()));
        assert!(!srt_only.contains(&"-ojf".to_string()));
        assert!(srt_only.contains(&"-ng".to_string()));
    }

    #[test]
    fn build_whisper_args_injects_max_context_when_supported() {
        let caps_ok = tools::WhisperCaps { max_context: true };
        let args = build_whisper_args(
            Path::new("model.bin"),
            Path::new("audio.wav"),
            "out",
            "en",
            false,
            true,
            &caps_ok,
            64,
        );
        assert!(args.windows(2).any(|w| w == ["--max-context", "64"]));

        let disabled = build_whisper_args(
            Path::new("model.bin"),
            Path::new("audio.wav"),
            "out",
            "en",
            false,
            true,
            &caps_ok,
            -1,
        );
        assert!(!disabled.contains(&"--max-context".to_string()));

        let caps_missing = tools::WhisperCaps { max_context: false };
        let fallback = build_whisper_args(
            Path::new("model.bin"),
            Path::new("audio.wav"),
            "out",
            "en",
            false,
            true,
            &caps_missing,
            64,
        );
        assert!(!fallback.contains(&"--max-context".to_string()));
    }

    #[test]
    fn transcribe_options_deserializes_word_timestamps_flags() {
        let snake: TranscribeOptions =
            serde_json::from_str(r#"{"language":"en","word_timestamps":false}"#).unwrap();
        assert_eq!(snake.word_timestamps, Some(false));

        let camel: TranscribeOptions =
            serde_json::from_str(r#"{"language":"en","wordTimestamps":false}"#).unwrap();
        assert_eq!(camel.word_timestamps, Some(false));

        let omitted: TranscribeOptions = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
        assert_eq!(omitted.word_timestamps, None);
    }
}
