use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub output_dir: String,
    pub quality: String,
    pub extract_mp3: bool,
    pub transcribe: bool,
    pub language: String,
    pub model: String,
    pub open_folder: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
    #[serde(default = "default_true")]
    pub use_embedded_cookies: bool,
    #[serde(default)]
    pub cookies_file: String,
    #[serde(default = "default_true")]
    pub auto_download_model: bool,
    /// 推理设备：auto / cpu / gpu
    #[serde(default = "default_compute")]
    pub compute: String,
    /// 启用 VAD 静音裁剪，防止片头配乐/静音段产生幻觉
    #[serde(default = "default_true")]
    pub vad_enabled: bool,
    /// VAD 后端模式："pyannote_cut_merge" (WhisperX 17.7MB Pyannote + Max-Gap 切块) | "silero" | "off"
    #[serde(default = "default_vad_mode")]
    pub vad_mode: String,
    /// Silero VAD 回退语音判定阈值（默认 0.25，兼顾影视轻气声与防静音幻觉）
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    /// whisper.cpp --max-context 上限（64 抑制长上下文复读雪崩；-1 全量，0 禁用上下文）
    #[serde(default = "default_max_context")]
    pub max_context: i32,
}

impl Settings {
    pub fn effective_vad_mode(&self) -> &str {
        if !self.vad_enabled || self.vad_mode.eq_ignore_ascii_case("off") {
            "off"
        } else if self.vad_mode.eq_ignore_ascii_case("silero") {
            "silero"
        } else {
            "pyannote_cut_merge"
        }
    }
}

fn default_compute() -> String {
    "auto".into()
}

fn default_concurrency() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

fn default_vad_mode() -> String {
    "pyannote_cut_merge".into()
}

fn default_vad_threshold() -> f32 {
    0.25
}

fn default_max_context() -> i32 {
    64
}

impl Default for Settings {
    fn default() -> Self {
        let output_dir = dirs::video_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("YT-Whisper")
            .to_string_lossy()
            .to_string();
        Self {
            output_dir,
            quality: "720".into(),
            extract_mp3: true,
            transcribe: true,
            language: "en".into(),
            model: "medium.en".into(),
            open_folder: false,
            concurrency: default_concurrency(),
            use_embedded_cookies: true,
            cookies_file: String::new(),
            auto_download_model: true,
            compute: default_compute(),
            vad_enabled: true,
            vad_mode: default_vad_mode(),
            vad_threshold: default_vad_threshold(),
            max_context: default_max_context(),
        }
    }
}

pub fn settings_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("无法定位配置目录: {e}"))?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("settings.json"))
}

pub fn load(app: &tauri::AppHandle) -> Settings {
    let defaults = Settings::default();
    let Ok(path) = settings_path(app) else {
        return defaults;
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        let _ = save(app, &defaults);
        return defaults;
    };
    // 兼容带 BOM 的文件
    let cleaned = raw.trim_start_matches('\u{feff}');
    serde_json::from_str::<Settings>(cleaned).unwrap_or(defaults)
}

pub fn save(app: &tauri::AppHandle, settings: &Settings) -> Result<(), String> {
    let path = settings_path(app)?;
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    fs::write(path, json).map_err(|e| format!("保存设置失败: {e}"))
}
