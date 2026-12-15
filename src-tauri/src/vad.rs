use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tauri::{AppHandle, Manager};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct VadChunk {
    pub start_ms: i64,
    pub wav_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct PyannoteVadResult {
    pub audio_duration_ms: i64,
    pub chunks: Vec<VadChunk>,
}

#[derive(Deserialize)]
struct ManifestFile {
    #[serde(default)]
    audio_duration_ms: i64,
    #[serde(default)]
    chunks: Vec<ManifestChunk>,
}

#[derive(Deserialize)]
struct ManifestChunk {
    start_ms: i64,
    wav: String,
}

/// 将 Windows 本地路径转换为 WSL `/mnt/<drive>/...` 路径（保留非盘符路径原样）。
pub fn win_to_wsl_path(p: &Path) -> String {
    let raw = p.to_string_lossy().replace('\\', "/");
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = raw[2..].trim_start_matches('/');
        if rest.is_empty() {
            format!("/mnt/{drive}")
        } else {
            format!("/mnt/{drive}/{rest}")
        }
    } else {
        raw
    }
}

/// 解析 `wsl.exe -l -q` 输出（Windows 下默认为 UTF-16LE，且可能带 BOM 与空行）。
pub fn parse_wsl_distro_list(raw: &[u8]) -> Vec<String> {
    let text = if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        decode_utf16le(&raw[2..])
    } else if raw.iter().skip(1).step_by(2).take(16).filter(|&&b| b == 0).count() >= 2 {
        decode_utf16le(raw)
    } else {
        String::from_utf8_lossy(raw).to_string()
    };

    let mut out = Vec::new();
    for line in text.lines() {
        let cleaned = line
            .trim()
            .trim_start_matches('\u{feff}')
            .trim_start_matches('*')
            .trim();
        if !cleaned.is_empty() && !out.iter().any(|x| x == cleaned) {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn decode_wsl_output(raw: &[u8]) -> String {
    raw.split(|&b| b == b'\n')
        .map(|line| {
            let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
            if trimmed.iter().skip(1).step_by(2).take(16).filter(|&&b| b == 0).count() >= 2 {
                decode_utf16le(trimmed)
                    .trim_matches(|c: char| c == '\u{feff}' || c == '\0' || c.is_whitespace())
                    .to_string()
            } else {
                String::from_utf8_lossy(trimmed).trim().to_string()
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 解析内置 `pyannote_vad.py` 与 `whisperx-vad.bin` 路径。
pub fn resolve_pyannote_vad_assets(app: &AppHandle) -> Option<(PathBuf, PathBuf)> {
    let mut dirs = Vec::new();
    if let Ok(res) = app.path().resource_dir() {
        dirs.push(res.join("resources"));
        dirs.push(res);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("resources"));
            dirs.push(parent.to_path_buf());
        }
    }
    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources"));

    let script = dirs
        .iter()
        .map(|d| d.join("pyannote_vad.py"))
        .find(|p| p.is_file())?;

    let mut model_candidates: Vec<PathBuf> = dirs
        .iter()
        .map(|d| d.join("whisperx-vad.bin"))
        .collect();
    model_candidates.push(crate::tools::models_dir(app).join("whisperx-vad.bin"));
    model_candidates.push(PathBuf::from(r"D:\projects\whisperX\whisperx\assets\pytorch_model.bin"));

    let model = model_candidates
        .into_iter()
        .find(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > 1_000_000)?;

    Some((script, model))
}

/// 探测可用 WSL2 发行版与 `/opt/diarize-venv/bin/python`（无 shell 引号转义风险）。
pub fn discover_wsl_diarize_python() -> Option<(String, String)> {
    let mut list_cmd = std::process::Command::new("wsl.exe");
    list_cmd
        .args(["-l", "-q"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    list_cmd.creation_flags(CREATE_NO_WINDOW);
    let out = list_cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let distros = parse_wsl_distro_list(&out.stdout);
    let candidates = [
        "/opt/diarize-venv/bin/python",
        "/root/diarize-venv/bin/python",
    ];
    for distro in distros {
        for py in candidates {
            let mut probe = std::process::Command::new("wsl.exe");
            probe
                .args(["-d", &distro, "-e", "test", "-x", py])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            probe.creation_flags(CREATE_NO_WINDOW);
            if probe.status().map(|s| s.success()).unwrap_or(false) {
                return Some((distro, py.to_string()));
            }
        }
    }
    None
}

/// 调用 WSL2 Pyannote VAD + Max-Gap Cut & Merge 对 `audio.wav` 切块。
pub async fn run_pyannote_vad(
    distro: &str,
    python_bin: &str,
    script_path: &Path,
    model_path: &Path,
    wav_path: &Path,
    out_dir: &Path,
) -> Result<PyannoteVadResult, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("创建 VAD 切片目录失败: {e}"))?;

    let wsl_script = win_to_wsl_path(script_path);
    let wsl_model = win_to_wsl_path(model_path);
    let wsl_wav = win_to_wsl_path(wav_path);
    let wsl_out = win_to_wsl_path(out_dir);

    let mut cmd = tokio::process::Command::new("wsl.exe");
    cmd.args([
        "-d",
        distro,
        "-e",
        python_bin,
        &wsl_script,
        "--wav",
        &wsl_wav,
        "--out-dir",
        &wsl_out,
        "--model",
        &wsl_model,
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("拉起 WSL2 Pyannote VAD 失败: {e}"))?;

    if !output.status.success() {
        let code = output.status.code().unwrap_or(-1);
        let stderr = decode_wsl_output(&output.stderr);
        let stdout = decode_wsl_output(&output.stdout);
        let tail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!("Pyannote VAD 退出码 {code}: {tail}"));
    }

    let manifest_path = out_dir.join("chunks_manifest.json");
    let raw_manifest = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("读取 VAD 清单失败 ({}): {e}", manifest_path.display()))?;
    let parsed: ManifestFile = serde_json::from_str(&raw_manifest)
        .map_err(|e| format!("解析 VAD 清单 JSON 失败: {e}"))?;

    let chunks = parsed
        .chunks
        .into_iter()
        .map(|c| VadChunk {
            start_ms: c.start_ms,
            wav_path: out_dir.join(&c.wav),
        })
        .collect();

    Ok(PyannoteVadResult {
        audio_duration_ms: parsed.audio_duration_ms,
        chunks,
    })
}

pub fn format_srt_timestamp(ms: i64) -> String {
    let clamped = ms.max(0);
    let h = clamped / 3_600_000;
    let m = (clamped % 3_600_000) / 60_000;
    let s = (clamped % 60_000) / 1_000;
    let rem = clamped % 1_000;
    format!("{h:02}:{m:02}:{s:02},{rem:03}")
}

pub fn parse_srt_timestamp(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    let (hms, ms_str) = trimmed.split_once(',').or_else(|| trimmed.split_once('.'))?;
    let mut parts = hms.split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec: i64 = parts.next()?.trim().parse().ok()?;
    let ms: i64 = ms_str.trim().parse().ok()?;
    Some(h * 3_600_000 + m * 60_000 + sec * 1_000 + ms)
}

fn chunk_artifact_path(wav_path: &Path, ext: &str) -> PathBuf {
    let file_name = wav_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chunk.wav");
    wav_path.with_file_name(format!("{file_name}.{ext}"))
}

/// 将各语音块的 `.wav.srt` 加上对应 `chunk.start_ms` 偏移，按原片全局时间轴拼接。
pub fn stitch_chunk_srts(chunks: &[VadChunk], out_srt: &Path) -> Result<usize, String> {
    let mut blocks = Vec::new();
    let mut cue_idx = 0usize;

    for chunk in chunks {
        let candidate = chunk_artifact_path(&chunk.wav_path, "srt");
        let fallback = chunk.wav_path.with_extension("srt");
        let srt_path = if candidate.is_file() {
            candidate
        } else if fallback.is_file() {
            fallback
        } else {
            continue;
        };
        let raw = std::fs::read_to_string(&srt_path)
            .map_err(|e| format!("读取分段字幕失败 ({}): {e}", srt_path.display()))?;
        let normalized = raw.replace("\r\n", "\n");
        for raw_blk in normalized.split("\n\n") {
            let lines: Vec<&str> = raw_blk.lines().collect();
            if lines.len() < 3 {
                continue;
            }
            let Some((left, right)) = lines[1].split_once("-->") else {
                continue;
            };
            let (Some(s_ms), Some(e_ms)) = (parse_srt_timestamp(left), parse_srt_timestamp(right)) else {
                continue;
            };
            let body = lines[2..].join("\n");
            if body.trim().is_empty() {
                continue;
            }
            cue_idx += 1;
            let gs = (chunk.start_ms + s_ms).max(0);
            let ge = (chunk.start_ms + e_ms).max(gs + 1);
            blocks.push(format!(
                "{cue_idx}\n{} --> {}\n{body}",
                format_srt_timestamp(gs),
                format_srt_timestamp(ge)
            ));
        }
    }

    let content = if blocks.is_empty() {
        String::new()
    } else {
        format!("{}\n", blocks.join("\n\n"))
    };
    std::fs::write(out_srt, content).map_err(|e| format!("写入拼接 SRT 失败: {e}"))?;
    Ok(cue_idx)
}

fn shift_timestamps_and_offsets(obj: &mut serde_json::Map<String, Value>, offset_ms: i64) {
    let mut shifted_from = None;
    let mut shifted_to = None;

    if let Some(Value::Object(offsets)) = obj.get_mut("offsets") {
        if let Some(f) = offsets.get("from").and_then(|v| v.as_i64()) {
            let nf = (f + offset_ms).max(0);
            offsets.insert("from".into(), json!(nf));
            shifted_from = Some(nf);
        }
        if let Some(t) = offsets.get("to").and_then(|v| v.as_i64()) {
            let nt = (t + offset_ms).max(shifted_from.unwrap_or(0));
            offsets.insert("to".into(), json!(nt));
            shifted_to = Some(nt);
        }
    }

    if let Some(Value::Object(ts)) = obj.get_mut("timestamps") {
        if let Some(f) = shifted_from {
            ts.insert("from".into(), json!(format_srt_timestamp(f)));
        }
        if let Some(t) = shifted_to {
            ts.insert("to".into(), json!(format_srt_timestamp(t)));
        }
    }
}

/// 将各语音块的 `.wav.json` (`-ojf`) 按 `chunk.start_ms` 平移全部 segment 与 token 时间戳并合并。
pub fn stitch_chunk_jsons(chunks: &[VadChunk], out_json: &Path) -> Result<usize, String> {
    let mut base_doc: Option<serde_json::Map<String, Value>> = None;
    let mut merged_segments: Vec<Value> = Vec::new();

    for chunk in chunks {
        let candidate = chunk_artifact_path(&chunk.wav_path, "json");
        let fallback = chunk.wav_path.with_extension("json");
        let json_path = if candidate.is_file() {
            candidate
        } else if fallback.is_file() {
            fallback
        } else {
            continue;
        };
        let raw = std::fs::read_to_string(&json_path)
            .map_err(|e| format!("读取分段 JSON 失败 ({}): {e}", json_path.display()))?;
        let mut val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("解析分段 JSON 失败 ({}): {e}", json_path.display()))?;
        let Some(root) = val.as_object_mut() else {
            continue;
        };

        let segs = root
            .remove("transcription")
            .and_then(|v| match v {
                Value::Array(arr) => Some(arr),
                _ => None,
            })
            .unwrap_or_default();

        if base_doc.is_none() {
            base_doc = Some(root.clone());
        }

        for mut seg in segs {
            if let Some(seg_obj) = seg.as_object_mut() {
                shift_timestamps_and_offsets(seg_obj, chunk.start_ms);
                if let Some(Value::Array(tokens)) = seg_obj.get_mut("tokens") {
                    for tok in tokens {
                        if let Some(tok_obj) = tok.as_object_mut() {
                            shift_timestamps_and_offsets(tok_obj, chunk.start_ms);
                        }
                    }
                }
            }
            merged_segments.push(seg);
        }
    }

    let mut out_root = base_doc.unwrap_or_default();
    let count = merged_segments.len();
    out_root.insert("transcription".into(), Value::Array(merged_segments));
    let body = serde_json::to_string_pretty(&Value::Object(out_root))
        .map_err(|e| format!("序列化拼接 JSON 失败: {e}"))?;
    std::fs::write(out_json, body).map_err(|e| format!("写入拼接 JSON 失败: {e}"))?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_to_wsl_path_maps_drive_letters() {
        assert_eq!(
            win_to_wsl_path(Path::new(r"D:\projects\echo\test.wav")),
            "/mnt/d/projects/echo/test.wav"
        );
        assert_eq!(
            win_to_wsl_path(Path::new(r"C:\Users\ybf2\audio.wav")),
            "/mnt/c/Users/ybf2/audio.wav"
        );
    }

    #[test]
    fn parse_wsl_distro_list_handles_utf16le_with_bom() {
        let text = "\u{feff}Ubuntu-24.04\r\ndocker-desktop\r\n";
        let mut bytes = Vec::new();
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            parse_wsl_distro_list(&bytes),
            vec!["Ubuntu-24.04".to_string(), "docker-desktop".to_string()]
        );
    }

    #[test]
    fn stitch_chunk_srts_and_jsons_apply_offsets_cleanly() {
        let dir = std::env::temp_dir().join(format!("ytw-vad-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let c0_wav = dir.join("chunk_000.wav");
        let c1_wav = dir.join("chunk_001.wav");
        std::fs::write(&c0_wav, b"").unwrap();
        std::fs::write(&c1_wav, b"").unwrap();

        std::fs::write(
            dir.join("chunk_000.wav.srt"),
            "1\n00:00:00,500 --> 00:00:02,000\nHello world.\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("chunk_001.wav.srt"),
            "1\n00:00:01,000 --> 00:00:03,250\nSecond chunk.\n",
        )
        .unwrap();

        std::fs::write(
            dir.join("chunk_000.wav.json"),
            serde_json::to_string(&json!({
                "model": { "type": "medium" },
                "transcription": [{
                    "timestamps": { "from": "00:00:00,500", "to": "00:00:02,000" },
                    "offsets": { "from": 500, "to": 2000 },
                    "text": " Hello",
                    "tokens": [{
                        "text": " Hello",
                        "timestamps": { "from": "00:00:00,500", "to": "00:00:01,200" },
                        "offsets": { "from": 500, "to": 1200 }
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("chunk_001.wav.json"),
            serde_json::to_string(&json!({
                "transcription": [{
                    "timestamps": { "from": "00:00:01,000", "to": "00:00:03,250" },
                    "offsets": { "from": 1000, "to": 3250 },
                    "text": " Second",
                    "tokens": [{
                        "text": " Second",
                        "timestamps": { "from": "00:00:01,000", "to": "00:00:02,000" },
                        "offsets": { "from": 1000, "to": 2000 }
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let chunks = vec![
            VadChunk {
                start_ms: 100,
                wav_path: c0_wav,
            },
            VadChunk {
                start_ms: 35_000,
                wav_path: c1_wav,
            },
        ];

        let out_srt = dir.join("out.srt");
        let count = stitch_chunk_srts(&chunks, &out_srt).unwrap();
        assert_eq!(count, 2);
        let srt = std::fs::read_to_string(&out_srt).unwrap();
        assert!(srt.contains("1\n00:00:00,600 --> 00:00:02,100\nHello world."));
        assert!(srt.contains("2\n00:00:36,000 --> 00:00:38,250\nSecond chunk."));

        let out_json = dir.join("out.json");
        let jcount = stitch_chunk_jsons(&chunks, &out_json).unwrap();
        assert_eq!(jcount, 2);
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
        assert_eq!(parsed["transcription"][0]["offsets"]["from"], 600);
        assert_eq!(parsed["transcription"][0]["tokens"][0]["offsets"]["to"], 1300);
        assert_eq!(parsed["transcription"][1]["offsets"]["from"], 36_000);
        assert_eq!(parsed["transcription"][1]["timestamps"]["to"], "00:00:38,250");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
