# YT Lite (Native Rust)

A lightweight, single-file native YouTube browser powered by Rust (`eframe`/`egui` + `wgpu`), `yt-dlp`, `Deno`, and `mpv`.
No WebView2, no Electron, no browser engine, no login required.

## Sharing & Running (`YT-Lite.exe`)

Send someone **`YT-Lite.exe`** — nothing else is needed to launch it.

> **Windows SmartScreen note:** Because the executable is unsigned, Windows may show *"Windows protected your PC"* on first launch. Click **More info → Run anyway**.

On first run, if `yt-dlp`, `Deno`, or `mpv` is missing, YT Lite opens a **First-time setup** dialog:
- **Install missing dependencies** installs them automatically via `winget` (using `--scope machine` when run as administrator).
- If `winget` is missing or fails, click **Direct download (yt-dlp + deno)** to fetch standalone binaries into `%LOCALAPPDATA%\dev.ytlite.desktop\bin\`, and **Open mpv.io** to install `mpv`.
- YT Lite automatically detects tools installed via WinGet, `.deno\bin`, `C:\Program Files\MPV Player`, and its own `bin\` folder — no restart or `PATH` edits required.

## Features

- **Home feed:** Subscriptions fetched via YouTube RSS with `yt-dlp` fallback (max 2 processes at once).
- **Search:** Load more results (`24`, `48`, `72`, …), **Sort** (`Relevance`, `Newest`, `Most viewed`, `Longest`), and **Hide Shorts (≤ 60s)**.
- **Channel pages:** Click any channel name (or right-click → **Open channel**) to browse that channel's uploads and subscribe/unsubscribe.
- **Google Takeout `subscriptions.csv` import & export (no OAuth/login):**
  1. Open [Google Takeout](https://takeout.google.com/settings/takeout/custom/youtube) and export your YouTube subscriptions.
  2. In YT Lite → **Subscriptions** → **Import subscriptions.csv**.
  3. Export your local list anytime with **Export CSV**.
- **Sleep while playing:** Closes the GUI while `mpv` runs (~160 MB total RAM with 24 MiB cache at 1080p) and automatically reopens right where you left off when `mpv` closes.
- **Resume playback:** Saves `mpv` watch-later positions locally in `%LOCALAPPDATA%\dev.ytlite.desktop\watch_later\` so long videos resume where you left off.
- **Configurable settings:** Max resolution (`720p`–`2160p` / `Best`), buffer cache size (`16` / `24` / `48` / `96` / `Auto` or custom MiB), Sleep while playing, Resume playback, extra `mpv` flags, custom binary paths, and one-click `yt-dlp -U`.

## Keyboard Shortcuts

- `/` — Focus search bar
- Click thumbnail or title — Play in `mpv`
- Right-click or `⋮` — Play, Audio only, Open channel, Copy URL, Bookmark, Subscribe, Remove from history

## Graphics Backend Options

On Windows, YT Lite defaults to **DirectX 12** (bypassing Vulkan, which can crash on older Intel UHD drivers). You can override it from the command line or a shortcut target:
- `YT-Lite.exe --gl` — OpenGL (often lower RAM on integrated Intel graphics, e.g. ~138 MB)
- `YT-Lite.exe --dx12` — Force DirectX 12
- `YT-Lite.exe --vulkan` — Opt in to Vulkan

## Build from Source

```powershell
cd native
cargo test
cargo build --release
```

Output binary: `native/target/release/yt-lite-native.exe` (copied to `YT-Lite.exe` in the repo root).

## Data Locations (Windows)

- Subscriptions, history, bookmarks, settings: `%APPDATA%\dev.ytlite.desktop\data.json`
- Logs, sleep session, watch-later positions: `%LOCALAPPDATA%\dev.ytlite.desktop\`
- Direct-downloaded `yt-dlp.exe` / `deno.exe`: `%LOCALAPPDATA%\dev.ytlite.desktop\bin\`
