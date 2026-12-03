use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::gdrive::GdriveManager;
use crate::remote_server::RemoteServerManager;
use crate::store::JsonStore;
use crate::transcode::TranscodeManager;
use crate::window_ctrl::WindowController;
use crate::ytdl::YtdlManager;

#[derive(Clone)]
pub struct AppState {
    pub user_data_dir: PathBuf,
    pub covers_dir: PathBuf,
    pub lyrics_cache_dir: PathBuf,
    pub ab_cache_dir: PathBuf,
    pub library: JsonStore,
    pub settings: JsonStore,
    pub playlists: JsonStore,
    pub stats: JsonStore,
    pub scanning: Arc<AtomicBool>,
    pub is_quitting: Arc<AtomicBool>,
    pub gdrive: GdriveManager,
    pub transcode: TranscodeManager,
    pub ytdl: YtdlManager,
    pub remote: RemoteServerManager,
    pub win_ctrl: WindowController,
    pub media_port: u16,
    pub media_token: String,
}
