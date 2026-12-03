use crate::scanner::sha1_hex;
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

const TEXT_FIELDS: &[&str] = &["title", "artist", "album", "albumArtist", "genre"];
const NUM_FIELDS: &[&str] = &["year", "track", "disc"];

fn clean_value(key: &str, v: &Value) -> Option<Value> {
    if v.is_null() {
        return None;
    }
    if NUM_FIELDS.contains(&key) {
        let n = if let Some(num) = v.as_i64() {
            Some(num)
        } else if let Some(s) = v.as_str() {
            s.trim().parse::<i64>().ok()
        } else {
            None
        };
        return n.filter(|&x| x > 0).map(|x| json!(x));
    }
    let s = if let Some(str_v) = v.as_str() {
        str_v.trim().to_string()
    } else {
        v.to_string().trim().to_string()
    };
    if s.is_empty() {
        None
    } else {
        Some(json!(s))
    }
}

pub fn apply_patch(track: &mut Value, patch: &Value) {
    let Some(track_obj) = track.as_object_mut() else {
        return;
    };
    if !track_obj.get("custom").map(|v| v.is_object()).unwrap_or(false) {
        track_obj.insert("custom".to_string(), json!({}));
    }
    let custom = track_obj
        .get_mut("custom")
        .and_then(|v| v.as_object_mut())
        .unwrap();

    if let Some(fields) = patch.get("fields").and_then(|v| v.as_object()) {
        for (k, raw) in fields {
            if !TEXT_FIELDS.contains(&k.as_str()) && !NUM_FIELDS.contains(&k.as_str()) {
                continue;
            }
            match clean_value(k, raw) {
                Some(cleaned) => {
                    custom.insert(k.clone(), cleaned);
                }
                None => {
                    custom.remove(k);
                }
            }
        }
    }

    if let Some(rating_val) = patch.get("rating") {
        let raw_num = rating_val
            .as_i64()
            .or_else(|| rating_val.as_str().and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0);
        let r = raw_num.clamp(0, 5);
        if r > 0 {
            custom.insert("rating".to_string(), json!(r));
        } else {
            custom.remove("rating");
        }
    }

    if let Some(fav_val) = patch.get("favorite") {
        let on = fav_val.as_bool().unwrap_or(false);
        if on {
            custom.insert("favorite".to_string(), json!(true));
        } else {
            custom.remove("favorite");
        }
    }

    if let Some(cover_val) = patch.get("cover") {
        if let Some(s) = cover_val.as_str().filter(|s| !s.is_empty()) {
            custom.insert("cover".to_string(), json!(s));
        } else {
            custom.remove("cover");
        }
    }

    if patch.get("addTags").is_some() || patch.get("removeTags").is_some() {
        let mut set = BTreeSet::<String>::new();
        if let Some(existing) = custom.get("tags").and_then(|v| v.as_array()) {
            for item in existing {
                if let Some(s) = item.as_str() {
                    set.insert(s.to_string());
                }
            }
        }
        if let Some(adds) = patch.get("addTags").and_then(|v| v.as_array()) {
            for item in adds {
                if let Some(s) = item.as_str() {
                    set.insert(s.to_string());
                }
            }
        }
        if let Some(rms) = patch.get("removeTags").and_then(|v| v.as_array()) {
            for item in rms {
                if let Some(s) = item.as_str() {
                    set.remove(s);
                }
            }
        }
        if set.is_empty() {
            custom.remove("tags");
        } else {
            custom.insert(
                "tags".to_string(),
                json!(set.into_iter().collect::<Vec<_>>()),
            );
        }
    }
}

pub fn write_to_file(track: &mut Value, patch: &Value) -> Value {
    let track_path_str = track
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let track_path = Path::new(&track_path_str);
    let ext = track_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();

    if !matches!(ext.as_str(), ".mp3" | ".flac" | ".m4a" | ".ogg" | ".opus") {
        return json!({ "ok": false, "reason": "format tidak mendukung penulisan tag" });
    }

    let fields = patch.get("fields").and_then(|v| v.as_object());
    let mut written: Vec<String> = Vec::new();
    let mut cleaned_vals: Vec<(String, Value)> = Vec::new();

    if let Some(f) = fields {
        for key in TEXT_FIELDS.iter().chain(NUM_FIELDS.iter()) {
            if let Some(raw) = f.get(*key) {
                if let Some(cv) = clean_value(key, raw) {
                    written.push((*key).to_string());
                    cleaned_vals.push(((*key).to_string(), cv));
                }
            }
        }
    }

    let cover_path = patch
        .get("cover")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            patch
                .get("cover")
                .filter(|v| !v.is_null())
                .and_then(|_| {
                    track
                        .get("custom")
                        .and_then(|c| c.get("cover"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
        });

    if written.is_empty() && cover_path.is_none() {
        return json!({ "ok": true, "written": [] });
    }

    let Ok(probe) = Probe::open(track_path) else {
        return json!({ "ok": false, "reason": "gagal membuka file" });
    };
    let mut tagged_file = match probe.read() {
        Ok(f) => f,
        Err(e) => return json!({ "ok": false, "reason": e.to_string() }),
    };

    if tagged_file.primary_tag_mut().is_none() {
        let tt = tagged_file.primary_tag_type();
        tagged_file.insert_tag(Tag::new(tt));
    }

    let Some(tag) = tagged_file.primary_tag_mut() else {
        return json!({ "ok": false, "reason": "tag tidak tersedia" });
    };

    for (key, cv) in &cleaned_vals {
        match key.as_str() {
            "title" => {
                if let Some(s) = cv.as_str() {
                    tag.set_title(s.to_string());
                }
            }
            "artist" => {
                if let Some(s) = cv.as_str() {
                    tag.set_artist(s.to_string());
                }
            }
            "album" => {
                if let Some(s) = cv.as_str() {
                    tag.set_album(s.to_string());
                }
            }
            "albumArtist" => {
                if let Some(s) = cv.as_str() {
                    tag.insert_text(ItemKey::AlbumArtist, s.to_string());
                }
            }
            "genre" => {
                if let Some(s) = cv.as_str() {
                    tag.set_genre(s.to_string());
                }
            }
            "year" => {
                if let Some(n) = cv.as_u64() {
                    tag.set_year(n as u32);
                }
            }
            "track" => {
                if let Some(n) = cv.as_u64() {
                    tag.set_track(n as u32);
                }
            }
            "disc" => {
                if let Some(n) = cv.as_u64() {
                    tag.set_disk(n as u32);
                }
            }
            _ => {}
        }
    }

    if let Some(cp) = &cover_path {
        match fs::read(cp) {
            Ok(bytes) => {
                let c_ext = Path::new(cp)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                let mime = match c_ext.as_str() {
                    "png" => MimeType::Png,
                    "webp" => MimeType::Unknown("image/webp".to_string()),
                    _ => MimeType::Jpeg,
                };
                tag.remove_picture_type(PictureType::CoverFront);
                tag.push_picture(Picture::new_unchecked(
                    PictureType::CoverFront,
                    Some(mime),
                    None,
                    bytes,
                ));
            }
            Err(e) => return json!({ "ok": false, "reason": e.to_string() }),
        }
    }

    if let Err(e) = tagged_file.save_to_path(track_path, WriteOptions::default()) {
        return json!({ "ok": false, "reason": e.to_string() });
    }

    if let Some(track_obj) = track.as_object_mut() {
        if let Some(meta) = track_obj.get_mut("meta").and_then(|v| v.as_object_mut()) {
            for (k, v) in cleaned_vals {
                meta.insert(k, v);
            }
            if let Some(cp) = &cover_path {
                meta.insert("cover".to_string(), json!(cp));
                meta.insert("coverSource".to_string(), json!("embedded"));
            }
        }
        if let Some(custom) = track_obj.get_mut("custom").and_then(|v| v.as_object_mut()) {
            for k in &written {
                custom.remove(k);
            }
            if cover_path.is_some() {
                custom.remove("cover");
            }
        }
        if let Ok(st) = fs::metadata(track_path) {
            track_obj.insert("size".to_string(), json!(st.len()));
            let ms = st
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            track_obj.insert("mtimeMs".to_string(), json!(ms));
        }
    }

    json!({ "ok": true, "written": written })
}

pub fn import_cover(src: &Path, covers_dir: &Path) -> Result<String, String> {
    let _ = fs::create_dir_all(covers_dir);
    let buf = fs::read(src).map_err(|e| e.to_string())?;
    let hash = &sha1_hex(&buf)[..20];
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_else(|| ".jpg".to_string());
    let dest = covers_dir.join(format!("custom-{hash}{ext}"));
    if !dest.exists() {
        fs::write(&dest, buf).map_err(|e| e.to_string())?;
    }
    Ok(dest.to_string_lossy().to_string())
}
