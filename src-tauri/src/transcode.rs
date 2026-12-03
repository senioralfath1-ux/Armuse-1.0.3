use crate::scanner::sha1_hex;
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub ext: &'static str,
    pub note: &'static str,
    pub args: &'static [&'static str],
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "aac-256",
        label: "AAC 256 kbps",
        ext: "m4a",
        note: "kelas streaming kualitas tinggi",
        args: &["-c:a", "aac", "-b:a", "256k", "-movflags", "+faststart"],
    },
    Preset {
        id: "aac-128",
        label: "AAC 128 kbps",
        ext: "m4a",
        note: "streaming hemat data",
        args: &["-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart"],
    },
    Preset {
        id: "mp3-320",
        label: "MP3 320 kbps",
        ext: "mp3",
        note: "MP3 kualitas tertinggi",
        args: &["-c:a", "libmp3lame", "-b:a", "320k"],
    },
    Preset {
        id: "mp3-128",
        label: "MP3 128 kbps",
        ext: "mp3",
        note: "MP3 standar lama",
        args: &["-c:a", "libmp3lame", "-b:a", "128k"],
    },
    Preset {
        id: "opus-96",
        label: "Opus 96 kbps",
        ext: "opus",
        note: "codec modern, efisien",
        args: &["-c:a", "libopus", "-b:a", "96k"],
    },
    Preset {
        id: "opus-48",
        label: "Opus 48 kbps",
        ext: "opus",
        note: "sangat rendah, untuk melatih telinga",
        args: &["-c:a", "libopus", "-b:a", "48k"],
    },
];

const KEEP_FILES: usize = 30;

#[derive(Clone, Debug)]
pub struct ResolvedFfmpeg {
    pub path: String,
    pub source: String,
    pub version: String,
}

static RESOLVED_FFMPEG: OnceLock<Option<ResolvedFfmpeg>> = OnceLock::new();

fn probe_ffmpeg(bin_path: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(bin_path);
    cmd.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let re = Regex::new(r"ffmpeg version (\S+)").ok()?;
    let ver = re
        .captures(&stdout)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "?".to_string());
    Some(ver)
}

pub fn resolve_ffmpeg(app: Option<&AppHandle>) -> Option<ResolvedFfmpeg> {
    if let Some(cached) = RESOLVED_FFMPEG.get() {
        return cached.clone();
    }

    let bin_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let mut cands: Vec<(String, String)> = Vec::new();

    if let Ok(env_p) = std::env::var("RD_FFMPEG") {
        let t = env_p.trim();
        if !t.is_empty() {
            cands.push((t.to_string(), "RD_FFMPEG".to_string()));
        }
    }
    if let Some(a) = app {
        if let Ok(res_dir) = a.path().resource_dir() {
            cands.push((
                res_dir.join("bin").join(bin_name).to_string_lossy().to_string(),
                "bundled-resource".to_string(),
            ));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push((
                dir.join("bin").join(bin_name).to_string_lossy().to_string(),
                "exe-bin".to_string(),
            ));
        }
    }
    cands.push((
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("bin")
            .join(bin_name)
            .to_string_lossy()
            .to_string(),
        "dev-bin".to_string(),
    ));
    cands.push((bin_name.to_string(), "PATH".to_string()));

    let mut found = None;
    for (p, src) in cands {
        if let Some(ver) = probe_ffmpeg(&p) {
            found = Some(ResolvedFfmpeg {
                path: p,
                source: src,
                version: ver,
            });
            break;
        }
    }
    let _ = RESOLVED_FFMPEG.set(found.clone());
    found
}

#[derive(Clone)]
pub struct TranscodeManager {
    active: Arc<Mutex<Option<Arc<ActiveJob>>>>,
}

struct ActiveJob {
    cancelled: AtomicBool,
    pids: Mutex<Vec<u32>>,
}

impl ActiveJob {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            pids: Mutex::new(Vec::new()),
        }
    }
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let pids = self.pids.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for pid in pids {
            kill_pid(pid);
        }
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output();
    }
}

impl TranscodeManager {
    pub fn new() -> Self {
        Self {
            active: Arc::new(Mutex::new(None)),
        }
    }

    pub fn cancel(&self) -> bool {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.as_ref() {
            job.cancel();
            true
        } else {
            false
        }
    }

    pub fn status(&self, app: &AppHandle, ab_dir: &Path) -> Value {
        let ff = resolve_ffmpeg(Some(app));
        let cache = cache_info(ab_dir);
        match ff {
            Some(info) => json!({
                "available": true,
                "source": info.source,
                "version": info.version,
                "cache": cache
            }),
            None => json!({
                "available": false,
                "cache": cache
            }),
        }
    }

    pub fn preset_list(&self) -> Value {
        let items: Vec<Value> = PRESETS
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "label": p.label,
                    "ext": p.ext,
                    "note": p.note
                })
            })
            .collect();
        Value::Array(items)
    }

    pub async fn clear_cache(&self, ab_dir: &Path) -> Value {
        self.cancel();
        let before = cache_info(ab_dir);
        let _ = tokio::fs::remove_dir_all(ab_dir).await;
        json!({
            "ok": true,
            "freed": before.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0),
            "files": before.get("files").and_then(|v| v.as_u64()).unwrap_or(0)
        })
    }

    pub async fn prepare(
        &self,
        app: &AppHandle,
        track: &Value,
        preset_id: &str,
        cache_dir: &Path,
    ) -> Value {
        let Some(ff) = resolve_ffmpeg(Some(app)) else {
            return json!({ "ok": false, "code": "no-ffmpeg", "error": "ffmpeg tidak ditemukan." });
        };
        let Some(preset) = PRESETS.iter().find(|p| p.id == preset_id) else {
            return json!({ "ok": false, "error": "Preset tidak dikenal." });
        };
        let track_path = track.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if tokio::fs::metadata(track_path).await.is_err() {
            return json!({
                "ok": false,
                "error": "File lagu tidak bisa dibaca (folder sedang tidak terhubung?)."
            });
        }

        self.cancel();
        let mine = Arc::new(ActiveJob::new());
        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(mine.clone());
        }

        let res = self
            .run_prepare(app, &ff.path, track, preset, cache_dir, &mine)
            .await;

        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().map(|g| Arc::ptr_eq(g, &mine)).unwrap_or(false) {
            *guard = None;
        }
        res
    }

    async fn run_prepare(
        &self,
        app: &AppHandle,
        ff_path: &str,
        track: &Value,
        preset: &Preset,
        cache_dir: &Path,
        job: &Arc<ActiveJob>,
    ) -> Value {
        let _ = tokio::fs::create_dir_all(cache_dir).await;
        let track_id = track.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let track_path = track.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let size = track.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let mtime_ms = track
            .get("mtimeMs")
            .and_then(|v| v.as_f64())
            .map(|n| n.round() as i64)
            .unwrap_or(0);
        let duration = track.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);

        let key_raw = format!("{track_path}|{size}|{mtime_ms}|{}|1", preset.id);
        let key = &sha1_hex(key_raw.as_bytes())[..20];
        let out = cache_dir.join(format!("{key}.{}", preset.ext));
        let tmp = cache_dir.join(format!("{key}.part.{}", preset.ext));

        let fmt = track.get("fmt");
        let channels = fmt
            .and_then(|f| f.get("channels"))
            .and_then(|v| v.as_u64())
            .unwrap_or(2);
        let sample_rate = fmt
            .and_then(|f| f.get("sampleRate"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        let cached = tokio::fs::metadata(&out)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false);

        if !cached {
            let mut args: Vec<String> = vec![
                "-nostdin".into(),
                "-v".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                track_path.into(),
                "-map".into(),
                "0:a:0".into(),
                "-vn".into(),
                "-map_metadata".into(),
                "-1".into(),
            ];
            if channels > 2 {
                args.push("-ac".into());
                args.push("2".into());
            }
            if sample_rate > 48000 {
                let target_sr = if sample_rate % 44100 == 0 {
                    44100
                } else {
                    48000
                };
                args.push("-ar".into());
                args.push(target_sr.to_string());
            }
            for a in preset.args {
                args.push((*a).to_string());
            }
            args.push("-progress".into());
            args.push("pipe:1".into());
            args.push("-nostats".into());
            args.push(tmp.to_string_lossy().to_string());

            let run_res = run_ffmpeg_progress(
                ff_path,
                &args,
                job,
                duration,
                app,
                track_id,
            )
            .await;

            match run_res {
                Err(Cancelled) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return json!({ "ok": false, "cancelled": true, "error": "Dibatalkan." });
                }
                Ok((code, stderr)) => {
                    if code != 0 {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        let why = if stderr.contains("Unknown encoder")
                            || stderr.contains("not found")
                        {
                            format!(
                                "ffmpeg yang terpasang tidak mendukung encoder untuk {}.",
                                preset.label
                            )
                        } else {
                            let last_line = stderr
                                .trim()
                                .lines()
                                .last()
                                .unwrap_or("")
                                .chars()
                                .take(160)
                                .collect::<String>();
                            if last_line.is_empty() {
                                format!("ffmpeg gagal (kode {code}).")
                            } else {
                                format!("ffmpeg gagal ({last_line}).")
                            }
                        };
                        return json!({ "ok": false, "error": why });
                    }
                    if tokio::fs::rename(&tmp, &out).await.is_err() {
                        let _ = tokio::fs::remove_file(&out).await;
                        if let Err(e) = tokio::fs::rename(&tmp, &out).await {
                            return json!({ "ok": false, "error": e.to_string() });
                        }
                    }
                }
            }
        }

        let multi = channels > 2;
        let mut gain_db = 0.0_f64;
        let mut level_matched = false;
        if !multi {
            let out_str = out.to_string_lossy().to_string();
            let (va, vb) = tokio::join!(
                mean_volume(ff_path, track_path, job),
                mean_volume(ff_path, &out_str, job)
            );
            if job.cancelled.load(Ordering::SeqCst) {
                return json!({ "ok": false, "cancelled": true, "error": "Dibatalkan." });
            }
            if let (Some(a), Some(b)) = (va, vb) {
                let diff = (a - b).clamp(-6.0, 6.0);
                gain_db = (diff * 10.0).round() / 10.0;
                level_matched = true;
            }
        }

        prune(cache_dir, &out);
        let bytes = tokio::fs::metadata(&out)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let _ = app.emit("ab:progress", json!({ "id": track_id, "pct": 100 }));

        json!({
            "ok": true,
            "path": out.to_string_lossy().to_string(),
            "bytes": bytes,
            "srcBytes": size,
            "gainDb": gain_db,
            "levelMatched": level_matched,
            "surround": multi,
            "cached": cached
        })
    }
}

struct Cancelled;

async fn run_ffmpeg_progress(
    bin: &str,
    args: &[String],
    job: &Arc<ActiveJob>,
    duration: f64,
    app: &AppHandle,
    track_id: &str,
) -> Result<(i32, String), Cancelled> {
    if job.cancelled.load(Ordering::SeqCst) {
        return Err(Cancelled);
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Ok((-1, e.to_string())),
    };
    if let Some(pid) = child.id() {
        job.pids.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let app_c = app.clone();
    let tid = track_id.to_string();
    let out_task = tauri::async_runtime::spawn(async move {
        let Some(out) = stdout else { return };
        let mut lines = BufReader::new(out).lines();
        if let Ok(re) = Regex::new(r"out_time_(?:us|ms)=(\d+)") {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(cap) = re.captures(&line) {
                    if let (Some(m), true) = (cap.get(1), duration > 0.0) {
                        if let Ok(us) = m.as_str().parse::<f64>() {
                            let pct = ((us / 1_000_000.0 / duration) * 100.0)
                                .round()
                                .clamp(0.0, 99.0) as u32;
                            let _ = app_c.emit("ab:progress", json!({ "id": tid, "pct": pct }));
                        }
                    }
                }
            }
        }
    });

    let err_task = tauri::async_runtime::spawn(async move {
        let Some(err) = stderr else {
            return String::new();
        };
        let mut buf = String::new();
        let mut lines = BufReader::new(err).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if buf.len() < 65536 {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        buf
    });

    let status = child.wait().await;
    let _ = out_task.await;
    let stderr_str = err_task.await.unwrap_or_default();

    if job.cancelled.load(Ordering::SeqCst) {
        return Err(Cancelled);
    }
    let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
    Ok((code, stderr_str))
}

async fn mean_volume(bin: &str, file: &str, job: &Arc<ActiveJob>) -> Option<f64> {
    if job.cancelled.load(Ordering::SeqCst) {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-i",
        file,
        "-map",
        "0:a:0",
        "-vn",
        "-af",
        "volumedetect",
        "-f",
        "null",
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().ok()?;
    if let Some(pid) = child.id() {
        job.pids.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
    }
    let out = child.wait_with_output().await.ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let re = Regex::new(r"mean_volume:\s*(-?[\d.]+|-inf) dB").ok()?;
    let cap = re.captures(&stderr)?;
    let val = cap.get(1)?.as_str();
    if val == "-inf" {
        None
    } else {
        val.parse::<f64>().ok()
    }
}

fn prune(dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(PathBuf, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let m = e.metadata().ok()?.modified().ok()?;
            Some((p, m))
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1));
    let keep_name = keep.file_name();
    for (p, _) in items.into_iter().skip(KEEP_FILES) {
        if p.file_name() != keep_name {
            let _ = fs::remove_file(p);
        }
    }
}

pub fn cache_info(dir: &Path) -> Value {
    let Ok(entries) = fs::read_dir(dir) else {
        return json!({ "files": 0, "bytes": 0 });
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for e in entries.flatten() {
        if let Ok(m) = e.metadata() {
            if m.is_file() {
                files += 1;
                bytes += m.len();
            }
        }
    }
    json!({ "files": files, "bytes": bytes })
}
