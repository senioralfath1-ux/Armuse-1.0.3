use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

static RE_TRACK_NUM: OnceLock<Regex> = OnceLock::new();
static RE_EXT: OnceLock<Regex> = OnceLock::new();
static RE_NOISE: OnceLock<Regex> = OnceLock::new();
static RE_FEAT_BRACKET: OnceLock<Regex> = OnceLock::new();
static RE_FEAT_TAIL: OnceLock<Regex> = OnceLock::new();
static RE_WS: OnceLock<Regex> = OnceLock::new();

pub fn slug(s: &str) -> String {
    s.nfkd()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

pub struct TrackMetaNorm {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
}

pub fn resolve_track_meta(track: &Value) -> TrackMetaNorm {
    let custom = track.get("custom");
    let meta = track.get("meta");
    let get_str = |k: &str| -> Option<String> {
        custom
            .and_then(|c| c.get(k))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                meta.and_then(|m| m.get(k))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
            .or_else(|| {
                track
                    .get(k)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
    };

    let title = get_str("title").unwrap_or_default();
    let artist = get_str("artist")
        .or_else(|| get_str("albumArtist"))
        .unwrap_or_default();
    let album = get_str("album").unwrap_or_default();
    let duration = track
        .get("duration")
        .and_then(|v| v.as_f64())
        .or_else(|| meta.and_then(|m| m.get("duration")).and_then(|v| v.as_f64()))
        .unwrap_or(0.0);

    TrackMetaNorm {
        title,
        artist,
        album,
        duration,
    }
}

pub fn clean_title(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return s;
    }
    let re_num = RE_TRACK_NUM.get_or_init(|| Regex::new(r"^\d+[\s.\-_]+").unwrap());
    s = re_num.replace(&s, "").into_owned();

    let re_ext =
        RE_EXT.get_or_init(|| Regex::new(r"(?i)\.(mp3|flac|m4a|wav|ogg|opus|aac)$").unwrap());
    s = re_ext.replace(&s, "").into_owned();

    let re_noise = RE_NOISE.get_or_init(|| {
        Regex::new(r"(?i)[(\[{\uff08\u3010](?:official\s*(?:video|audio|music\s*video|lyric\s*video|mv)?|video\s*klip|music\s*video|lyric\s*video|audio|mv|visualizer|remastered(?:\s*\d{4})?|remaster|live(?:\s*\d{4})?)[)\]}\uff09\u3011]").unwrap()
    });
    s = re_noise.replace_all(&s, "").into_owned();

    let re_fb = RE_FEAT_BRACKET.get_or_init(|| {
        Regex::new(r"(?i)[(\[{\uff08\u3010]\s*(?:feat|ft|featuring)\.?\s*[^)\]}\uff09\u3011]+[)\]}\uff09\u3011]").unwrap()
    });
    s = re_fb.replace_all(&s, "").into_owned();

    let re_ft = RE_FEAT_TAIL.get_or_init(|| Regex::new(r"(?i)\s+(?:feat|ft|featuring)\.?\s+.+$").unwrap());
    s = re_ft.replace(&s, "").into_owned();

    let re_ws = RE_WS.get_or_init(|| Regex::new(r"\s+").unwrap());
    re_ws.replace_all(&s, " ").trim().to_string()
}

pub fn clean_artist(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let lower = s.to_lowercase();
    if [
        "artis tidak dikenal",
        "unknown artist",
        "不明なアーティスト",
        "unknown",
        "various artists",
    ]
    .contains(&lower.as_str())
    {
        return String::new();
    }
    let re_ft = RE_FEAT_TAIL.get_or_init(|| Regex::new(r"(?i)\s+(?:feat|ft|featuring)\.?\s+.+$").unwrap());
    re_ft.replace(s, "").trim().to_string()
}

fn cache_file(dir: &Path, track: &Value, custom_query: Option<&str>) -> PathBuf {
    let norm = resolve_track_meta(track);
    let key = match custom_query {
        Some(q) if !q.trim().is_empty() => format!("q_{}", slug(q)),
        _ => format!("{}-{}", slug(&clean_artist(&norm.artist)), slug(&clean_title(&norm.title))),
    };
    let name = if key.is_empty() || key == "-" {
        "track".to_string()
    } else {
        key
    };
    let safe_name = if name.chars().count() > 64 || name.len() > 80 {
        let prefix: String = name.chars().take(40).collect();
        let prefix = prefix.trim_end_matches(['-', '_']);
        let hash: String = crate::scanner::sha1_hex(name.as_bytes()).chars().take(16).collect();
        if prefix.is_empty() {
            format!("track-{hash}")
        } else {
            format!("{prefix}-{hash}")
        }
    } else {
        name
    };
    dir.join(format!("{safe_name}.json"))
}

async fn get_cached(dir: &Path, track: &Value, custom_query: Option<&str>) -> Option<Value> {
    let f = cache_file(dir, track, custom_query);
    let raw = tokio::fs::read_to_string(&f).await.ok()?;
    serde_json::from_str(&raw).ok()
}

async fn set_cached(dir: &Path, track: &Value, custom_query: Option<&str>, data: &Value) {
    if !data.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        return;
    }
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    let f = cache_file(dir, track, custom_query);
    let tmp = f.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(data) {
        if tokio::fs::write(&tmp, bytes).await.is_ok() {
            if tokio::fs::rename(&tmp, &f).await.is_err() {
                let _ = fs::remove_file(&f);
                let _ = fs::rename(&tmp, &f);
            }
        }
    }
}

fn pick_best_lrclib(list: &[Value], duration: Option<i64>) -> Option<Value> {
    if list.is_empty() {
        return None;
    }
    if let Some(dur) = duration {
        if let Some(found) = list.iter().find(|x| {
            let has_synced = x
                .get("syncedLyrics")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            let d = x.get("duration").and_then(|v| v.as_f64()).map(|n| n.round() as i64);
            has_synced && d.map(|dd| (dd - dur).abs() <= 3).unwrap_or(false)
        }) {
            return Some(found.clone());
        }
    }
    if let Some(found) = list.iter().find(|x| {
        x.get("syncedLyrics")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }) {
        return Some(found.clone());
    }
    let first = &list[0];
    let ok = first
        .get("syncedLyrics")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false)
        || first
            .get("plainLyrics")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        || first
            .get("instrumental")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    if ok {
        Some(first.clone())
    } else {
        None
    }
}

pub async fn fetch_fast_lyrics(track: &Value, custom_query: Option<&str>) -> Value {
    let norm = resolve_track_meta(track);
    let cq = custom_query.map(|s| s.trim()).filter(|s| !s.is_empty());
    let mut title = if cq.is_some() {
        String::new()
    } else {
        clean_title(&norm.title)
    };
    let mut artist = if cq.is_some() {
        String::new()
    } else {
        clean_artist(&norm.artist)
    };
    let album_lower = norm.album.to_lowercase();
    let album = if norm.album.is_empty()
        || ["tanpa album", "no album", "アルバムなし", "single", "lagu lepas"]
            .contains(&album_lower.as_str())
    {
        String::new()
    } else {
        norm.album.clone()
    };
    let duration = if norm.duration > 0.0 {
        Some(norm.duration.round() as i64)
    } else {
        None
    };

    if cq.is_none() && artist.is_empty() && title.contains(" - ") {
        let mut parts = title.splitn(2, " - ");
        if let (Some(a), Some(t)) = (parts.next(), parts.next()) {
            artist = a.trim().to_string();
            title = t.trim().to_string();
        }
    }

    let query_str = if let Some(q) = cq {
        q.to_string()
    } else if artist.is_empty() {
        title.clone()
    } else {
        format!("{artist} {title}").trim().to_string()
    };

    if query_str.is_empty() {
        return json!({ "found": false });
    }

    let Ok(client) = reqwest::Client::builder()
        .user_agent("Armuse/1.1 (Desktop Music Player)")
        .build()
    else {
        return json!({ "found": false });
    };

    let t1_fut = async {
        if cq.is_some() || title.is_empty() {
            return None;
        }
        let mut params = vec![
            ("track_name", title.clone()),
            ("artist_name", artist.clone()),
        ];
        if !album.is_empty() {
            params.push(("album_name", album.clone()));
        }
        if let Some(d) = duration {
            params.push(("duration", d.to_string()));
        }
        let res = client
            .get("https://lrclib.net/api/get")
            .query(&params)
            .timeout(Duration::from_millis(3000))
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let j: Value = res.json().await.ok()?;
        let has = j.get("syncedLyrics").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
            || j.get("plainLyrics").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
            || j.get("instrumental").and_then(|v| v.as_bool()).unwrap_or(false);
        if has {
            Some(("LRCLIB (Exact)", j))
        } else {
            None
        }
    };

    let t2_fut = async {
        if cq.is_some() || title.is_empty() {
            return None;
        }
        let mut params = vec![("track_name", title.clone())];
        if !artist.is_empty() {
            params.push(("artist_name", artist.clone()));
        }
        let res = client
            .get("https://lrclib.net/api/search")
            .query(&params)
            .timeout(Duration::from_millis(3500))
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let list: Vec<Value> = res.json().await.ok()?;
        pick_best_lrclib(&list, duration).map(|d| ("LRCLIB", d))
    };

    let t3_fut = async {
        let res = client
            .get("https://lrclib.net/api/search")
            .query(&[("q", query_str.clone())])
            .timeout(Duration::from_millis(3500))
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let list: Vec<Value> = res.json().await.ok()?;
        pick_best_lrclib(&list, duration).map(|d| ("LRCLIB (Search)", d))
    };

    let (r1, r2, r3) = tokio::join!(t1_fut, t2_fut, t3_fut);
    if let Some((source, j)) = r1.or(r2).or(r3) {
        return json!({
            "found": true,
            "source": source,
            "synced": j.get("syncedLyrics").cloned().unwrap_or(Value::Null),
            "plain": j.get("plainLyrics").cloned().unwrap_or(Value::Null),
            "instrumental": j.get("instrumental").and_then(|v| v.as_bool()).unwrap_or(false),
            "trackName": j.get("trackName").cloned().unwrap_or(Value::Null),
            "artistName": j.get("artistName").cloned().unwrap_or(Value::Null)
        });
    }

    // Tier 3: Kugou fallback
    let kugou_fut = async {
        let s_url = format!(
            "http://songsearch.kugou.com/song_search_v2?keyword={}&page=1&pagesize=5&clientver=&platform=WebFilter",
            urlencoding::encode(&query_str)
        );
        let data: Value = client
            .get(&s_url)
            .timeout(Duration::from_millis(3000))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let lists = data.get("data")?.get("lists")?.as_array()?;
        let first = lists.first()?;
        let hash = first.get("FileHash")?.as_str()?;
        let c_url = format!(
            "http://krcs.kugou.com/search?ver=1&man=yes&client=mobi&keyword=&duration=&hash={hash}"
        );
        let cdata: Value = client
            .get(&c_url)
            .timeout(Duration::from_millis(3000))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let cand = cdata.get("candidates")?.as_array()?.first()?;
        let cid = cand.get("id").and_then(|v| v.as_str()).map(|s| s.to_string())
            .or_else(|| cand.get("id").and_then(|v| v.as_i64()).map(|n| n.to_string()))?;
        let accesskey = cand.get("accesskey")?.as_str()?;
        let d_url = format!(
            "http://lyrics.kugou.com/download?ver=1&client=pc&id={cid}&accesskey={accesskey}&fmt=lrc&charset=utf8"
        );
        let ddata: Value = client
            .get(&d_url)
            .timeout(Duration::from_millis(3000))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let content_b64 = ddata.get("content")?.as_str()?;
        let raw_bytes = base64::engine::general_purpose::STANDARD
            .decode(content_b64)
            .ok()?;
        let lrc = String::from_utf8(raw_bytes).ok()?;
        Some(json!({
            "found": true,
            "source": "Kugou",
            "synced": lrc,
            "plain": Value::Null,
            "instrumental": false,
            "trackName": cand.get("song").or_else(|| first.get("SongName")).cloned().unwrap_or(Value::Null),
            "artistName": cand.get("singer").or_else(|| first.get("SingerName")).cloned().unwrap_or(Value::Null)
        }))
    };

    kugou_fut.await.unwrap_or_else(|| json!({ "found": false }))
}

pub async fn get(
    track: &Value,
    cache_dir: &Path,
    online: bool,
    query: Option<&str>,
) -> Value {
    if let Some(mut cached) = get_cached(cache_dir, track, query).await {
        if cached.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(m) = cached.as_object_mut() {
                m.insert("fromCache".to_string(), json!(true));
            }
            return cached;
        }
    }

    if !online {
        return json!({ "found": false });
    }

    let mut data = fetch_fast_lyrics(track, query).await;
    if data.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        set_cached(cache_dir, track, query, &data).await;
        if let Some(m) = data.as_object_mut() {
            m.insert("fromCache".to_string(), json!(false));
        }
        return data;
    }

    json!({ "found": false })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_title_and_slug() {
        assert_eq!(clean_title("01 - Yoasobi - Idol (Official Video).mp3"), "Yoasobi - Idol");
        assert_eq!(clean_title("Song Name (feat. Someone)"), "Song Name");
        assert_eq!(slug("Café & Tea!"), "cafetea");
    }

    #[test]
    fn test_long_japanese_cache_file_shortened() {
        let dir = Path::new("cache_dir");
        let track1 = json!({
            "artist": "25時、ナイトコードで。×鏡音リン×鏡音レン",
            "title": "あの夏が飽和する。－ 25時、ナイトコードで。×鏡音リン×鏡音レン [プロセカ Color Coded Lyrics 歌詞] Long Edition Part 1"
        });
        let track2 = json!({
            "artist": "25時、ナイトコードで。×鏡音リン×鏡音レン",
            "title": "あの夏が飽和する。－ 25時、ナイトコードで。×鏡音リン×鏡音レン [プロセカ Color Coded Lyrics 歌詞] Long Edition Part 2"
        });
        let p1 = cache_file(dir, &track1, None);
        let p2 = cache_file(dir, &track2, None);
        let fname1 = p1.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert!(fname1.ends_with(".json"));
        assert!(fname1.chars().count() <= 64, "filename too long: {fname1}");
        assert!(fname1.len() <= 200, "filename byte length too long: {}", fname1.len());
        assert_ne!(p1, p2);
    }
}
