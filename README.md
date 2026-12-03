<p align="center">
  <img alt="Armuse Music Player" src="banner.jpg" width="100%">
</p>

<div align="center">

# Armuse — Rust Edition (`v1.1.0`)

</div>

<div align="center">

  Armuse is a free desktop music player app without ads or tracking — now rebuilt with a **native Rust + Tauri v2** backend while preserving **100% of features and the identical UI**.<br>
  Branch `rust` maintains full parity with Armuse Electron while shrinking the binary and installer dramatically.

</div>

<p align="center">
  <a href="https://github.com/senioralfath1-ux/Armuse-1.0.3/releases/tag/v1.1.0"><img src="https://img.shields.io/badge/Release-v1.1.0_(Rust)-orange?style=flat-square" alt="Release v1.1.0"></a>
  <img src="https://img.shields.io/badge/Built_with-Tauri_v2_%2B_Rust-dea584?style=flat-square" alt="Tauri v2 + Rust">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Freeware-blue.svg?style=flat-square" alt="License: Freeware"></a>
  <a href="https://saweria.co/alfaathhh"><img src="https://img.shields.io/badge/☕_Saweria-Support-f97316?style=flat-square&logo=buymeacoffee&logoColor=white" alt="Saweria"></a>
</p>

## Download

Grab **Armuse Rust (`v1.1.0`)** from the [Releases page](https://github.com/senioralfath1-ux/Armuse-1.0.3/releases/tag/v1.1.0) on branch `rust`.

| Platform | Installer / Binary | Notes |
|----------|--------------------|-------|
| Windows (`x64`) | `Armuse-Rust-Setup-1.1.0.exe` | Full NSIS bundle including `ffmpeg.exe` & `yt-dlp.exe` (`42.51 MiB`) |

> **Side-by-side coexistence:** Armuse Rust installs as **Armuse Rust** and stores its library/settings in `%APPDATA%\armuse-rust` (separate from Electron `%APPDATA%\armuse`). On first launch, existing Electron JSON/cache data is copied non-destructively if present. If port `4000` is occupied (for example when running Armuse Electron alongside Armuse Rust), the Mobile Companion server automatically falls back to `4001..=4010` (or `ARMUSE_REMOTE_PORT`).

## Electron `v1.0.3` vs Armuse Rust `v1.1.0`

| Metric | Electron (`v1.0.3`) | Armuse Rust (`v1.1.0`, Tauri v2) | Comparison |
|--------|---------------------|----------------------------------|------------|
| Windows NSIS Installer | `144.89 MiB` (`151,923,660` bytes) | `42.51 MiB` (`44,572,324` bytes) | **70.7% smaller** |
| Main App Executable | `234.86 MiB` (`246,264,832` bytes) | `18.13 MiB` (`19,014,656` bytes) | **92.3% smaller** |
| Core App + Bundled `ffmpeg` + `yt-dlp` | `467.91 MiB` (`490,635,525` bytes unpacked) | `114.11 MiB` (`119,652,623` bytes sum) | **75.6% smaller** |
| Backend Process RAM (`tasklist`) | `574.16 MiB` total (6 Electron procs, active 493-track session) | `47.13 MiB` Rust backend (`500.03 MiB` incl. 8 new OS WebView2 procs on clean smoke start) | Native Rust host without bundled Chromium |

## Features

- Bit-perfect Hi-Res Lossless (>48 kHz / 24-bit), FLAC/ALAC, and Dolby Atmos audio playback
- 10-band real-time equalizer with anti-clipping limiter and custom presets
- Instant lossless vs compressed A/B listening comparison test (`ffmpeg` transcoding)
- Synchronized multi-tier lyrics with real-time fetching from LRCLIB and Kugou
- Smart multi-script search (`jpSearch`) with Romaji, Kanji, and Kana transliteration
- Full-screen Now Playing stage with interactive audio spectrum visualizer
- iOS-inspired Dynamic Island mini player with 5 multitasking slides (`Alt + I`)
- Floating Mini Player mode with quick playlist access and volume controls (`Alt + M`)
- Mobile Companion PWA (`Axum` HTTP server + QR code) for iPhone & Android over LAN with offline caching
- Google Drive cloud streaming with instant byte-range playback & RAM burst buffer
- Built-in YouTube audio downloader with high-bitrate conversion (`yt-dlp` + `ffmpeg`)
- Listening habits stats and 6-slide exportable "Your Wrapped" recap (1080×1920)
- Light, Dark, and Liquid Glass themes with multi-language interface

## Screenshots

| Main Library & Album Grid | Now Playing & Synced Lyrics |
|:---:|:---:|
| <img src="docs/screenshots/dashboard-albums.png" width="100%" alt="Library"> | <img src="docs/screenshots/nowplaying-lyrics.png" width="100%" alt="Now Playing"> |

| Dynamic Island Mode (`Alt + I`) | Classic Floating Mini Player (`Alt + M`) |
|:---:|:---:|
| <img src="docs/screenshots/dynamic-island.png" width="100%" alt="Dynamic Island"> | <img src="docs/screenshots/mini-mode.png" width="100%" alt="Mini Player"> |

| 10-Band Graphic Equalizer | Audio Signal Path & DAC Info |
|:---:|:---:|
| <img src="docs/screenshots/equalizer-10band.png" width="100%" alt="Equalizer"> | <img src="docs/screenshots/quality-signal-path.png" width="100%" alt="Audio Quality"> |

| Built-in YouTube Downloader | Armuse Wrapped Annual Recap |
|:---:|:---:|
| <img src="docs/screenshots/youtube-downloader.png" width="100%" alt="YouTube Downloader"> | <img src="docs/screenshots/wrapped-recap.png" width="100%" alt="Wrapped Recap"> |

## Mobile Companion

Control Armuse or listen directly from your phone with the Mobile Companion PWA powered by the built-in Rust `Axum` server:

Open the **iPhone & Mobile** menu in the desktop app and scan the QR code (or navigate to `http://<your-pc-ip>:4000`). Add to Home Screen on iOS or Android for a native app experience with background audio and offline storage.

## Development

Armuse Rust (`v1.1.0`) is built with **Rust**, **Tauri v2**, **Axum**, **Tokio**, **Lofty**, and the existing vanilla HTML/CSS/JS frontend bridged through [src/tauri-bridge.js](src/tauri-bridge.js).

### Prerequisites

- Rust toolchain (`rustup` / `cargo` stable MSVC target)
- Node.js >= 18 & `npm` (`@tauri-apps/cli`)
- Windows 10/11 WebView2 Runtime (built into modern Windows)
- `ffmpeg.exe` & `yt-dlp.exe` placed in `src-tauri/bin/` (excluded from git due to GitHub file size limits; bundled into NSIS builds)

### Getting started

```bash
git clone -b rust https://github.com/senioralfath1-ux/Armuse-1.0.3.git
cd Armuse-1.0.3
npm install
npm run dev
```

### Useful commands

```bash
npm run dev                     # Launch Armuse Rust in Tauri development mode
npm run build                   # Build release binary + NSIS Windows installer
cargo test --manifest-path src-tauri/Cargo.toml   # Run Rust backend unit tests
```

Optional environment variables:
- `ARMUSE_DATA_DIR`: override the data directory (defaults to `%APPDATA%\armuse-rust`)
- `ARMUSE_REMOTE_PORT`: override the Mobile Companion server port (defaults to `4000`, auto-fallback `4000..=4010`)

## Shortcuts

| Shortcut | Scope | Action |
|----------|-------|--------|
| `Alt + I` | Global | Toggle Dynamic Island |
| `Alt + M` | Global | Toggle Mini Mode |
| `Alt + Space` | Global | Play / Pause in background |
| `Alt + ←` / `→` | Global | Previous / Next track |
| `Space` | App | Play / Pause |
| `Ctrl`/`Cmd` + `F` | App | Focus search bar |
| `A` / `B` | App | Switch A/B audio comparison |

## Community & Support

- ☕ **Saweria:** [saweria.co/alfaathhh](https://saweria.co/alfaathhh)
- ⭐ **GitHub:** Star the repository at [senioralfath1-ux/Armuse-1.0.3](https://github.com/senioralfath1-ux/Armuse-1.0.3)

## License

Custom Freeware (All Rights Reserved). See [LICENSE](LICENSE).
Free to download, install, and share for personal, non-commercial use. Modification or commercial resale is prohibited.
