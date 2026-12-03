use crate::transcode::resolve_ffmpeg;
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct ResolvedYtDlp {
    pub path: String,
    pub source: String,
    pub version: String,
}

static RESOLVED_YTDLP: OnceLock<Option<ResolvedYtDlp>> = OnceLock::new();
static HAS_NODE: OnceLock<bool> = OnceLock::new();

fn probe_bin(bin_path: &str, arg: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(bin_path);
    cmd.arg(arg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Some(if ver.is_empty() { "?".to_string() } else { ver })
}

fn has_node() -> bool {
    *HAS_NODE.get_or_init(|| probe_bin("node", "--version").is_some())
}

pub fn resolve_ytdlp(app: Option<&AppHandle>) -> Option<ResolvedYtDlp> {
    if let Some(cached) = RESOLVED_YTDLP.get() {
        return cached.clone();
    }

    let bin_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    let mut cands: Vec<(String, String)> = Vec::new();

    if let Ok(v) = std::env::var("ARMUSE_YTDLP") {
        let t = v.trim();
        if !t.is_empty() {
            cands.push((t.to_string(), "ARMUSE_YTDLP".to_string()));
        }
    }
    if let Ok(v) = std::env::var("RD_YTDLP") {
        let t = v.trim();
        if !t.is_empty() {
            cands.push((t.to_string(), "RD_YTDLP".to_string()));
        }
    }
    if let Some(a) = app {
        if let Ok(res_dir) = a.path().resource_dir() {
            cands.push((
                res_dir.join("bin").join(bin_name).to_string_lossy().to_string(),
                "resources-bin".to_string(),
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
        "bundled-local".to_string(),
    ));

    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data).join("Microsoft").join("WinGet");
            cands.push((
                base.join("Packages")
                    .join("yt-dlp.yt-dlp_Microsoft.Winget.Source_8wekyb3d8bbwe")
                    .join("yt-dlp.exe")
                    .to_string_lossy()
                    .to_string(),
                "winget-package".to_string(),
            ));
            cands.push((
                base.join("Links")
                    .join("yt-dlp.exe")
                    .to_string_lossy()
                    .to_string(),
                "winget-links".to_string(),
            ));
        }
    }

    cands.push((bin_name.to_string(), "PATH".to_string()));

    let mut found = None;
    for (p, src) in cands {
        if p.is_empty() {
            continue;
        }
        if let Some(ver) = probe_bin(&p, "--version") {
            found = Some(ResolvedYtDlp {
                path: p,
                source: src,
                version: ver,
            });
            break;
        }
    }
    let _ = RESOLVED_YTDLP.set(found.clone());
    found
}

#[derive(Clone)]
pub struct YtdlManager {
    active_pid: Arc<Mutex<Option<u32>>>,
    cancelled: Arc<AtomicBool>,
}

impl YtdlManager {
    pub fn new() -> Self {
        Self {
            active_pid: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn status(&self, app: &AppHandle) -> Value {
        let ytdl = resolve_ytdlp(Some(app));
        let ff = resolve_ffmpeg(Some(app));
        json!({
            "available": ytdl.is_some(),
            "ytdl": ytdl.map(|y| json!({ "version": y.version, "source": y.source, "path": y.path })),
            "ffmpeg": ff.map(|f| json!({ "version": f.version, "source": f.source, "path": f.path })),
        })
    }

    pub fn cancel(&self) -> bool {
        let mut guard = self.active_pid.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pid) = guard.take() {
            self.cancelled.store(true, Ordering::SeqCst);
            kill_tree(pid);
            true
        } else {
            false
        }
    }

    pub async fn get_info(&self, app: &AppHandle, url: &str) -> Value {
        let Some(ytdl) = resolve_ytdlp(Some(app)) else {
            return json!({ "ok": false, "error": "yt-dlp tidak ditemukan di sistem." });
        };
        let clean_url = url.trim();
        if clean_url.is_empty() {
            return json!({ "ok": false, "error": "URL YouTube belum diisi." });
        }

        let mut args = vec!["--dump-single-json", "--no-playlist", "--no-warnings"];
        if has_node() {
            args.extend(["--js-runtimes", "node:node"]);
        }
        args.push(clean_url);

        let mut cmd = Command::new(&ytdl.path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let out = match cmd.output().await {
            Ok(o) => o,
            Err(e) => return json!({ "ok": false, "error": e.to_string() }),
        };

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let code = out.status.code().unwrap_or(-1);
            return json!({
                "ok": false,
                "error": if err.is_empty() { format!("Gagal mengambil info video (kode {code})") } else { err }
            });
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let Ok(data) = serde_json::from_str::<Value>(&stdout) else {
            return json!({ "ok": false, "error": "Format data video tidak valid." });
        };

        let thumb = data
            .get("thumbnail")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                data.get("thumbnails")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|t| t.get("url"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();

        let channel = data
            .get("channel")
            .or_else(|| data.get("uploader"))
            .and_then(|v| v.as_str())
            .unwrap_or("YouTube");

        json!({
            "ok": true,
            "id": data.get("id").cloned().unwrap_or(Value::Null),
            "title": data.get("title").cloned().unwrap_or(Value::Null),
            "channel": channel,
            "duration": data.get("duration").cloned().unwrap_or(json!(0)),
            "durationString": data.get("duration_string").cloned().unwrap_or(json!("")),
            "thumbnail": thumb,
            "url": data.get("webpage_url").and_then(|v| v.as_str()).unwrap_or(clean_url)
        })
    }

    pub async fn download<F>(
        &self,
        app: &AppHandle,
        url: &str,
        format: &str,
        dest_dir: &Path,
        on_progress: F,
    ) -> Value
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        let Some(ytdl) = resolve_ytdlp(Some(app)) else {
            return json!({ "ok": false, "error": "yt-dlp tidak ditemukan." });
        };
        let Some(ff) = resolve_ffmpeg(Some(app)) else {
            return json!({ "ok": false, "error": "ffmpeg tidak ditemukan." });
        };
        if tokio::fs::create_dir_all(dest_dir).await.is_err() {
            return json!({ "ok": false, "error": "Folder tujuan tidak dapat diakses." });
        }

        self.cancel();
        self.cancelled.store(false, Ordering::SeqCst);

        let lower_fmt = format.to_lowercase();
        let audio_fmt = if ["mp3", "flac", "wav", "m4a", "opus"].contains(&lower_fmt.as_str()) {
            lower_fmt
        } else {
            "mp3".to_string()
        };

        let out_template = dest_dir.join("%(title)s.%(ext)s");
        let mut args: Vec<String> = vec![
            "--no-playlist".into(),
            "--newline".into(),
            "--no-warnings".into(),
        ];
        if has_node() {
            args.push("--js-runtimes".into());
            args.push("node:node".into());
        }
        args.extend([
            "-x".into(),
            "--audio-format".into(),
            audio_fmt.clone(),
            "--audio-quality".into(),
            "0".into(),
            "--embed-metadata".into(),
            "--ffmpeg-location".into(),
            ff.path,
            "-o".into(),
            out_template.to_string_lossy().to_string(),
        ]);
        if ["mp3", "flac", "m4a", "opus"].contains(&audio_fmt.as_str()) {
            args.push("--embed-thumbnail".into());
        }
        args.push(url.trim().to_string());

        let mut cmd = Command::new(&ytdl.path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return json!({ "ok": false, "error": e.to_string() }),
        };
        if let Some(pid) = child.id() {
            *self.active_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(pid);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let captured_file = Arc::new(Mutex::new(None::<String>));
        let cap_c = captured_file.clone();
        let fmt_c = audio_fmt.clone();
        let on_prog = Arc::new(on_progress);
        let prog_c = on_prog.clone();

        let out_task = tauri::async_runtime::spawn(async move {
            let Some(out) = stdout else { return };
            let mut lines = BufReader::new(out).lines();
            let Ok(re_pct) = Regex::new(
                r"(?i)\[download\]\s+([\d.]+)%\s+of\s+([^\s]+)\s+at\s+([^\s]+)\s+ETA\s+([^\s]+)",
            ) else {
                return;
            };
            let Ok(re_dest) = Regex::new(r"(?i)Destination:\s*(.+)$") else {
                return;
            };
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(m) = re_pct.captures(&line) {
                    let pct = m
                        .get(1)
                        .and_then(|x| x.as_str().parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let size = m.get(2).map(|x| x.as_str()).unwrap_or("");
                    let speed = m.get(3).map(|x| x.as_str()).unwrap_or("");
                    let eta = m.get(4).map(|x| x.as_str()).unwrap_or("");
                    let p_str = m.get(1).map(|x| x.as_str()).unwrap_or("0");
                    prog_c(json!({
                        "stage": "downloading",
                        "percent": pct,
                        "size": size,
                        "speed": speed,
                        "eta": eta,
                        "text": format!("Mengunduh: {p_str}% ({speed})")
                    }));
                    continue;
                }
                if line.contains("[ExtractAudio]") {
                    if let Some(m) = re_dest.captures(&line) {
                        if let Some(cap1) = m.get(1) {
                            *cap_c.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(cap1.as_str().trim().to_string());
                        }
                    }
                    prog_c(json!({
                        "stage": "converting",
                        "percent": 92,
                        "text": format!("Mengonversi ke {}...", fmt_c.to_uppercase())
                    }));
                } else if line.contains("[Metadata]") || line.contains("[Thumbnails]") {
                    prog_c(json!({
                        "stage": "metadata",
                        "percent": 97,
                        "text": "Menyematkan metadata & sampul..."
                    }));
                } else if line.contains("Destination:") {
                    if let Some(m) = re_dest.captures(&line) {
                        if let Some(cap1) = m.get(1) {
                            let mut g = cap_c.lock().unwrap_or_else(|e| e.into_inner());
                            if g.is_none() {
                                *g = Some(cap1.as_str().trim().to_string());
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
                buf.push_str(&line);
                buf.push('\n');
            }
            buf
        });

        let status = child.wait().await;
        let _ = out_task.await;
        let stderr_buf = err_task.await.unwrap_or_default();
        *self.active_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;

        if self.cancelled.load(Ordering::SeqCst) {
            return json!({ "ok": false, "cancelled": true, "error": "Unduhan dibatalkan." });
        }

        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        if code != 0 {
            let trimmed = stderr_buf.trim();
            return json!({
                "ok": false,
                "error": if trimmed.is_empty() { format!("Unduhan gagal (kode {code})") } else { trimmed.to_string() }
            });
        }

        let mut final_path = captured_file.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let ext_suffix = format!(".{audio_fmt}");
        if let Some(fp) = &final_path {
            if !fp.to_lowercase().ends_with(&ext_suffix) {
                let cand = Path::new(fp).with_extension(&audio_fmt);
                if cand.is_file() {
                    final_path = Some(cand.to_string_lossy().to_string());
                }
            }
        }

        if final_path
            .as_ref()
            .map(|p| !Path::new(p).exists())
            .unwrap_or(true)
        {
            if let Ok(entries) = fs::read_dir(dest_dir) {
                let mut newest: Option<(PathBuf, SystemTime)> = None;
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case(&audio_fmt))
                            .unwrap_or(false)
                    {
                        if let Ok(m) = entry.metadata().and_then(|m| m.modified()) {
                            if newest.as_ref().map(|(_, t)| m > *t).unwrap_or(true) {
                                newest = Some((p, m));
                            }
                        }
                    }
                }
                if let Some((p, m)) = newest {
                    if SystemTime::now()
                        .duration_since(m)
                        .map(|d| d.as_secs() < 60)
                        .unwrap_or(false)
                    {
                        final_path = Some(p.to_string_lossy().to_string());
                    }
                }
            }
        }

        on_prog(json!({ "stage": "done", "percent": 100, "text": "Selesai!" }));
        let filename = final_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        json!({
            "ok": true,
            "path": final_path,
            "filename": filename,
            "format": audio_fmt
        })
    }
}

fn kill_tree(pid: u32) {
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
