'use strict';
/* Jembatan API Armuse Rust (Tauri v2): menggantikan Electron preload.js dengan pemetaan 1:1
   untuk seluruh method window.api melalui window.__TAURI__.core.invoke & event.listen. */
(function () {
  const getTauri = () => window.__TAURI__ || null;

  function invoke(cmd, args) {
    const t = getTauri();
    if (!t || !t.core || typeof t.core.invoke !== 'function') {
      return Promise.reject(new Error('Tauri runtime tidak tersedia'));
    }
    return t.core.invoke(cmd, args);
  }

  function makeListener(eventName, cb) {
    const t = getTauri();
    if (!t || !t.event || typeof t.event.listen !== 'function') {
      return () => {};
    }
    let unlistenFn = null;
    let cancelled = false;
    t.event.listen(eventName, (ev) => {
      if (!cancelled && typeof cb === 'function') cb(ev.payload);
    }).then((fn) => {
      if (cancelled) {
        try { fn(); } catch (_) {}
      } else {
        unlistenFn = fn;
      }
    }).catch(() => {});
    return () => {
      cancelled = true;
      if (unlistenFn) {
        try { unlistenFn(); } catch (_) {}
        unlistenFn = null;
      }
    };
  }

  function getInit() {
    return window.__ARMUSE_INIT__ || {};
  }

  window.api = {
    loadLibrary: () => invoke('library_load'),
    scan: () => invoke('library_scan'),
    addFolder: () => invoke('library_add_folder'),
    removeFolder: (folder) => invoke('library_remove_folder', { folder }),
    updateTracks: (payload) => invoke('tracks_update', { payload }),
    pickCover: () => invoke('cover_pick'),
    saveSettings: (partial) => {
      const init = getInit();
      if (partial && typeof partial === 'object') {
        if (partial.theme) init.theme = partial.theme;
        if (partial.lang) init.lang = partial.lang;
      }
      return invoke('settings_set', { partial });
    },
    getThemeSync: () => {
      try {
        return getInit().theme || 'dark';
      } catch (_) {
        return 'dark';
      }
    },
    getLangSync: () => {
      try {
        return getInit().lang || 'id';
      } catch (_) {
        return 'id';
      }
    },
    reveal: (file) => invoke('shell_reveal', { file }),
    openExternal: (url) => invoke('shell_open_external', { url }),
    winMinimize: () => invoke('win_minimize'),
    winClose: () => invoke('win_close'),

    // Perbandingan kualitas (A/B)
    abStatus: () => invoke('ab_status'),
    abPresets: () => invoke('ab_presets'),
    abPrepare: (payload) => invoke('ab_prepare', { payload }),
    abCancel: () => invoke('ab_cancel'),
    abClear: () => invoke('ab_clear'),
    onAbProgress: (cb) => makeListener('ab:progress', cb),

    // YouTube Downloader & Konversi Audio
    ytdlStatus: () => invoke('ytdl_status'),
    ytdlInfo: (url) => invoke('ytdl_info', { url }),
    ytdlDownload: (payload) => invoke('ytdl_download', { payload }),
    ytdlCancel: () => invoke('ytdl_cancel'),
    ytdlDefaultFolder: () => invoke('ytdl_default_folder'),
    onYtdlProgress: (cb) => makeListener('ytdl:progress', cb),

    // Google Drive Cloud Streaming & Cache
    gdriveStatus: () => invoke('gdrive_status'),
    gdriveSaveUrl: (url) => invoke('gdrive_save_url', { url }),
    gdriveAddUrl: (url) => invoke('gdrive_add_url', { url }),
    gdriveRemoveUrl: (url) => invoke('gdrive_remove_url', { url }),
    gdriveSetMaxCache: (max) => invoke('gdrive_set_max_cache', { max }),
    gdriveSync: (url) => invoke('gdrive_sync', { url: url || null }),
    gdriveClearCache: () => invoke('gdrive_clear_cache'),
    gdriveOpenFolder: (type) => invoke('gdrive_open_folder', { folderType: type || 'cache' }),
    gdrivePrefetch: (fileId, path) => invoke('gdrive_prefetch', { fileId, path }),
    gdriveTrackStatus: (fileId) => invoke('gdrive_track_status', { fileId }),
    onGdriveProgress: (cb) => makeListener('gdrive:progress', cb),

    mediaUrl: (file) => {
      const init = getInit();
      const port = init.mediaPort || 0;
      const token = init.mediaToken || '';
      return `http://127.0.0.1:${port}/media?t=${encodeURIComponent(token)}&p=${encodeURIComponent(file || '')}`;
    },
    onScanProgress: (cb) => makeListener('scan:progress', cb),

    // Lirik
    getLyrics: (payload) => invoke('lyrics_get', { payload }),
    saveManualLyrics: (payload) => invoke('lyrics_save_manual', { payload }),

    // Playlist
    playlists: () => invoke('playlist_list'),
    createPlaylist: (name) => invoke('playlist_create', { name }),
    renamePlaylist: (id, name) => invoke('playlist_rename', { id, name }),
    deletePlaylist: (id) => invoke('playlist_delete', { id }),
    addToPlaylist: (id, ids) => invoke('playlist_add_tracks', { id, ids }),
    removeFromPlaylist: (id, trackId) => invoke('playlist_remove_track', { id, trackId }),
    setPlaylistCover: (id) => invoke('playlist_set_cover', { id }),
    clearPlaylistCover: (id) => invoke('playlist_clear_cover', { id }),

    // Statistik
    recordPlay: (id) => invoke('stats_record_play', { id }),
    addListenMs: (id, ms) => invoke('stats_add_ms', { id, ms }),
    getStats: () => invoke('stats_get'),
    resetStats: () => invoke('stats_reset'),

    // Mode mini & Dynamic Island
    enterMini: (origin) => invoke('win_enter_mini', { origin: origin || null }),
    exitMini: () => invoke('win_exit_mini'),
    setMiniMenuOpen: (open) => invoke('win_mini_menu', { open: !!open }),
    enterIsland: (origin) => invoke('win_enter_island', { origin: origin || null }),
    setIslandExpanded: (expanded) => invoke('win_island_expand', { expanded: !!expanded }),
    exitIsland: () => invoke('win_exit_island'),
    startWindowDrag: () => { invoke('win_drag_start').catch(() => {}); },
    stopWindowDrag: () => { invoke('win_drag_stop').catch(() => {}); },
    onIslandDock: (cb) => makeListener('win:island-dock', cb),

    remoteStatus: () => invoke('remote_status'),
    remoteToggle: () => invoke('remote_toggle'),
    saveImage: (payload) => invoke('image_save', { payload }),
    onModeChanging: (cb) => makeListener('win:mode-changing', cb),

    // Pintasan Keyboard Global
    getShortcuts: () => invoke('shortcuts_get'),
    resetShortcuts: () => invoke('shortcuts_reset'),
    onShortcutAction: (cb) => makeListener('shortcut:action', cb),
  };
})();
