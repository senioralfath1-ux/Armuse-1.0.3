use crate::audioformat::{extract_format, FMT_VERSION};
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::MimeType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use rayon::prelude::*;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

pub const AUDIO_EXTS: &[&str] = &[
    ".mp3", ".flac", ".m4a", ".aac", ".ogg", ".oga", ".opus", ".wav",
];
const COVER_RANK: &[&str] = &[
    "cover", "folder", "front", "album", "albumart", "artwork",
];

pub fn sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn track_id(path: &str) -> String {
    sha1_hex(path.as_bytes())[..16].to_string()
}

fn mime_to_ext(mime: Option<&MimeType>) -> &'static str {
    match mime {
        Some(MimeType::Png) => ".png",
        Some(MimeType::Unknown(s)) if s.eq_ignore_ascii_case("image/webp") => ".webp",
        _ => ".jpg",
    }
}

fn cover_rank(filename: &str) -> Option<usize> {
    let p = Path::new(filename);
    let ext = p.extension()?.to_str()?.to_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        return None;
    }
    let stem = p.file_stem()?.to_str()?.to_lowercase();
    COVER_RANK.iter().position(|&r| r == stem)
}

fn collect(folders: &[String]) -> (Vec<PathBuf>, HashMap<PathBuf, PathBuf>) {
    let mut files = Vec::new();
    let mut dir_covers: HashMap<PathBuf, (usize, PathBuf)> = HashMap::new();

    for folder in folders {
        for entry in WalkDir::new(folder)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                !e.file_name()
                    .to_str()
                    .map(|n| n.starts_with('.'))
                    .unwrap_or(false)
            })
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let name = entry.file_name().to_str().unwrap_or("");
            if name.starts_with('.') {
                continue;
            }
            let p = entry.path().to_path_buf();
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            if AUDIO_EXTS.contains(&ext.as_str()) {
                files.push(p);
            } else if let Some(rank) = cover_rank(name) {
                if let Some(parent) = p.parent() {
                    let parent_buf = parent.to_path_buf();
                    let replace = match dir_covers.get(&parent_buf) {
                        Some((cur_rank, _)) => rank < *cur_rank,
                        None => true,
                    };
                    if replace {
                        dir_covers.insert(parent_buf, (rank, p));
                    }
                }
            }
        }
    }

    let best_covers = dir_covers
        .into_iter()
        .map(|(dir, (_r, f))| (dir, f))
        .collect();
    (files, best_covers)
}

fn mtime_ms(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn read_meta(
    file: &Path,
    covers_dir: &Path,
    written_covers: &Mutex<HashSet<String>>,
) -> Result<(Value, f64, u32, String, Value), String> {
    let tagged_file = Probe::open(file)
        .map_err(|e| e.to_string())?
        .options(ParseOptions::new())
        .read()
        .map_err(|e| e.to_string())?;

    let props = tagged_file.properties();
    let file_type = tagged_file.file_type();
    let fmt = extract_format(file, Some(file_type), Some(props));
    let duration = props.duration().as_secs_f64();
    let bitrate = props
        .audio_bitrate()
        .or_else(|| props.overall_bitrate())
        .unwrap_or(0);
    let codec = fmt
        .get("codec")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let fallback_title = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    let mut title = fallback_title.clone();
    let mut artist = String::new();
    let mut album = String::new();
    let mut album_artist = String::new();
    let mut year: Option<u32> = None;
    let mut genre = String::new();
    let mut track_no: Option<u32> = None;
    let mut disc_no: Option<u32> = None;
    let mut cover: Option<String> = None;
    let mut cover_source: Option<&'static str> = None;

    if let Some(t) = tag {
        if let Some(v) = t.title().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            title = v;
        }
        if let Some(v) = t.artist().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            artist = v;
        }
        if let Some(v) = t.album().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            album = v;
        }
        if let Some(v) = t
            .get_string(&ItemKey::AlbumArtist)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            album_artist = v;
        }
        year = t.year().or_else(|| {
            t.get_string(&ItemKey::RecordingDate)
                .or_else(|| t.get_string(&ItemKey::Year))
                .and_then(|s| s.get(..4))
                .and_then(|y| y.parse::<u32>().ok())
        });
        if let Some(v) = t.genre().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            genre = v;
        }
        track_no = t.track();
        disc_no = t.disk();

        if let Some(pic) = t.pictures().first() {
            if !pic.data().is_empty() {
                let name = format!(
                    "{}{}",
                    &sha1_hex(pic.data())[..20],
                    mime_to_ext(pic.mime_type())
                );
                let out_path = covers_dir.join(&name);
                let need_check = {
                    let mut guard = written_covers.lock().unwrap_or_else(|e| e.into_inner());
                    guard.insert(name)
                };
                if need_check && !out_path.exists() {
                    let _ = fs::write(&out_path, pic.data());
                }
                cover = Some(out_path.to_string_lossy().to_string());
                cover_source = Some("embedded");
            }
        }
    }

    let meta = json!({
        "title": title,
        "artist": artist,
        "album": album,
        "albumArtist": album_artist,
        "year": year,
        "genre": genre,
        "track": track_no,
        "disc": disc_no,
        "cover": cover,
        "coverSource": cover_source
    });

    Ok((meta, duration, bitrate, codec, fmt))
}

pub struct ScanOutput {
    pub tracks: Vec<Value>,
    pub failed: usize,
    pub offline: Vec<String>,
}

pub fn scan<F>(
    folders: &[String],
    existing: &HashMap<String, Value>,
    covers_dir: &Path,
    on_progress: F,
) -> ScanOutput
where
    F: Fn(usize, usize, String) + Send + Sync,
{
    let _ = fs::create_dir_all(covers_dir);

    let mut online = Vec::new();
    let mut offline = Vec::new();
    for f in folders {
        if fs::read_dir(f).is_ok() {
            online.push(f.clone());
        } else {
            offline.push(f.clone());
        }
    }

    let (files, dir_covers) = collect(&online);
    let total = files.len();
    let done = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let written_covers = Arc::new(Mutex::new(HashSet::<String>::new()));

    let processed: Vec<Option<(String, Value)>> = files
        .par_iter()
        .map(|file| {
            let file_str = file.to_string_lossy().to_string();
            let id = track_id(&file_str);
            let st = match fs::metadata(file) {
                Ok(m) => m,
                Err(_) => {
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if d % 8 == 0 || d == total {
                        let name = file
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        on_progress(d, total, name);
                    }
                    return None;
                }
            };
            let st_size = st.len();
            let st_mtime = mtime_ms(&st);
            let folder_cover = file
                .parent()
                .and_then(|p| dir_covers.get(p))
                .map(|p| p.to_string_lossy().to_string());

            if let Some(old) = existing.get(&id) {
                let old_size = old.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                let old_mtime = old.get("mtimeMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let old_v = old
                    .get("fmt")
                    .and_then(|f| f.get("v"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if old_size == st_size
                    && (old_mtime - st_mtime).abs() < 1.0
                    && old_v == FMT_VERSION
                {
                    let mut cloned = old.clone();
                    let cover_src = cloned
                        .get("meta")
                        .and_then(|m| m.get("coverSource"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if cover_src != "embedded" {
                        if let Some(meta_obj) =
                            cloned.get_mut("meta").and_then(|m| m.as_object_mut())
                        {
                            meta_obj.insert(
                                "cover".to_string(),
                                folder_cover
                                    .as_ref()
                                    .map(|s| json!(s))
                                    .unwrap_or(Value::Null),
                            );
                            meta_obj.insert(
                                "coverSource".to_string(),
                                if folder_cover.is_some() {
                                    json!("folder")
                                } else {
                                    Value::Null
                                },
                            );
                        }
                    }
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if d % 8 == 0 || d == total {
                        let name = file
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        on_progress(d, total, name);
                    }
                    return Some((id, cloned));
                }
            }

            let (mut meta, duration, bitrate, codec, fmt) =
                match read_meta(file, covers_dir, &written_covers) {
                    Ok(res) => res,
                    Err(_) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        let fallback_title = file
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        (
                            json!({
                                "title": fallback_title,
                                "artist": "",
                                "album": "",
                                "albumArtist": "",
                                "year": Value::Null,
                                "genre": "",
                                "track": Value::Null,
                                "disc": Value::Null,
                                "cover": Value::Null,
                                "coverSource": Value::Null
                            }),
                            0.0,
                            0,
                            String::new(),
                            json!({ "v": FMT_VERSION }),
                        )
                    }
                };

            let has_cover = meta
                .get("cover")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if !has_cover {
                if let Some(fc) = &folder_cover {
                    if let Some(m) = meta.as_object_mut() {
                        m.insert("cover".to_string(), json!(fc));
                        m.insert("coverSource".to_string(), json!("folder"));
                    }
                }
            }

            let old = existing.get(&id);
            let added = old
                .and_then(|o| o.get("added"))
                .cloned()
                .unwrap_or_else(|| json!(now_ms()));
            let custom = old
                .and_then(|o| o.get("custom"))
                .cloned()
                .unwrap_or_else(|| json!({}));

            let track = json!({
                "id": id,
                "path": file_str,
                "size": st_size,
                "mtimeMs": st_mtime,
                "added": added,
                "meta": meta,
                "duration": duration,
                "bitrate": bitrate,
                "codec": codec,
                "fmt": fmt,
                "custom": custom
            });

            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            if d % 8 == 0 || d == total {
                let name = file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                on_progress(d, total, name);
            }

            Some((id, track))
        })
        .collect();

    let mut out: HashMap<String, Value> = HashMap::new();
    for item in processed.into_iter().flatten() {
        out.insert(item.0, item.1);
    }

    // Preserve tracks from currently disconnected folders (external HDD, etc.)
    for t in existing.values() {
        let tid = t.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let tpath = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if !tid.is_empty()
            && !out.contains_key(tid)
            && offline.iter().any(|f| tpath.starts_with(f))
        {
            out.insert(tid.to_string(), t.clone());
        }
    }

    ScanOutput {
        tracks: out.into_values().collect(),
        failed: failed.load(Ordering::Relaxed),
        offline,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_track_id_len() {
        let id = track_id("C:\\Music\\song.flac");
        assert_eq!(id.len(), 16);
    }
}
