use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::task::JoinHandle;

pub fn default_shortcuts() -> Value {
    json!({
        "enabled": true,
        "toggleIsland": "Alt+I",
        "toggleMini": "Alt+M",
        "playPause": "Alt+Space",
        "nextTrack": "Alt+Right",
        "prevTrack": "Alt+Left",
        "toggleWindow": "Alt+A"
    })
}

pub fn default_settings() -> Value {
    json!({
        "folders": [],
        "volume": 0.8,
        "shuffle": false,
        "repeat": "off",
        "sort": { "albums": "title", "songs": "title" },
        "eq": {
            "enabled": true,
            "preamp": 0,
            "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            "preset": "Flat",
            "custom": {}
        },
        "theme": "dark",
        "lang": "id",
        "shortcuts": default_shortcuts()
    })
}

pub fn resolve_data_dir() -> PathBuf {
    if let Ok(v) = std::env::var("ARMUSE_DATA_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(v) = std::env::var("RD_DATA_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("armuse-rust")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    if !src.is_dir() {
        return;
    }
    if fs::create_dir_all(dst).is_err() {
        return;
    }
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let p = entry.path();
            let target = dst.join(entry.file_name());
            if p.is_dir() {
                copy_dir_recursive(&p, &target);
            } else if p.is_file() && !target.exists() {
                let _ = fs::copy(&p, &target);
            }
        }
    }
}

/// Non-destructive first-launch import from Electron Armuse (`%APPDATA%/armuse`) into `%APPDATA%/armuse-rust`.
pub fn migrate_from_legacy_if_needed(data_dir: &Path) {
    let custom_env = std::env::var("ARMUSE_DATA_DIR").ok().filter(|s| !s.trim().is_empty()).is_some()
        || std::env::var("RD_DATA_DIR").ok().filter(|s| !s.trim().is_empty()).is_some();
    if custom_env {
        return;
    }
    if data_dir.join("library.json").exists() {
        return;
    }
    let Some(cfg) = dirs::config_dir() else {
        return;
    };
    let legacy = cfg.join("armuse");
    if !legacy.join("library.json").exists() {
        return;
    }
    let _ = fs::create_dir_all(data_dir);

    for name in [
        "library.json",
        "settings.json",
        "playlists.json",
        "stats.json",
        "gdrive-catalog.json",
        "gdrive-cache-index.json",
    ] {
        let s = legacy.join(name);
        let d = data_dir.join(name);
        if s.is_file() && !d.exists() {
            let _ = fs::copy(&s, &d);
        }
    }
    for dir_name in ["covers", "lyrics-cache", "gdrive-covers"] {
        let s = legacy.join(dir_name);
        let d = data_dir.join(dir_name);
        if s.is_dir() {
            copy_dir_recursive(&s, &d);
        }
    }
}

#[derive(Clone)]
pub struct JsonStore {
    pub file: PathBuf,
    defaults: Value,
    data: Arc<RwLock<Value>>,
    pending_save: Arc<std::sync::Mutex<Option<JoinHandle<()>>>>,
}

impl JsonStore {
    pub fn new(file: PathBuf, defaults: Value) -> Self {
        Self {
            file,
            defaults: defaults.clone(),
            data: Arc::new(RwLock::new(defaults)),
            pending_save: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn load(&self) -> Value {
        let mut merged = match &self.defaults {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        if let Ok(raw_str) = fs::read_to_string(&self.file) {
            if let Ok(Value::Object(raw_map)) = serde_json::from_str::<Value>(&raw_str) {
                for (k, v) in raw_map {
                    merged.insert(k, v);
                }
            }
        }
        let val = Value::Object(merged);
        if let Ok(mut guard) = self.data.write() {
            *guard = val.clone();
        }
        val
    }

    pub fn read(&self) -> Value {
        self.data
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.defaults.clone())
    }

    pub fn update<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Value) -> R,
    {
        let mut guard = self.data.write().expect("JsonStore RwLock poisoned");
        f(&mut guard)
    }

    pub fn flush(&self) {
        if let Ok(mut handle_guard) = self.pending_save.lock() {
            if let Some(h) = handle_guard.take() {
                h.abort();
            }
        }
        let snapshot = self.read();
        if let Some(parent) = self.file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut tmp_name = self
            .file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("store.json")
            .to_string();
        tmp_name.push_str(".tmp");
        let tmp = self.file.with_file_name(tmp_name);
        if let Ok(json_bytes) = serde_json::to_vec(&snapshot) {
            if fs::write(&tmp, json_bytes).is_ok() {
                if fs::rename(&tmp, &self.file).is_err() {
                    let _ = fs::remove_file(&self.file);
                    let _ = fs::rename(&tmp, &self.file);
                }
            }
        }
    }

    pub fn save_debounced(&self, delay_ms: u64) {
        let store = self.clone();
        if let Ok(mut handle_guard) = self.pending_save.lock() {
            if let Some(h) = handle_guard.take() {
                h.abort();
            }
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let h = rt.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    let _ = tokio::task::spawn_blocking(move || store.flush()).await;
                });
                *handle_guard = Some(h);
                return;
            }
        }
        self.flush();
    }
}
