# YT Lite

A small YouTube browser built with Tauri v2. Browsing uses RSS and `yt-dlp`; playback happens in `mpv`.

## 1. Prerequisites

Runtime tools:

| OS | Command |
|---|---|
| Windows | `winget install yt-dlp.yt-dlp DenoLand.Deno`, and install mpv from https://mpv.io/installation/ (add `mpv.exe` to PATH) |
| macOS | `brew install yt-dlp mpv deno` |
| Ubuntu/Debian | `sudo apt install mpv`, `pipx install "yt-dlp[default]"`, install Deno from https://docs.deno.com |

`yt-dlp` needs a JavaScript runtime (Deno by default) for YouTube. Distro `yt-dlp` packages are often too old.

Build tools: Node.js 20.19+ or 22.12+, Rust (https://rustup.rs), and:

- Windows: Microsoft C++ Build Tools (WebView2 ships with Windows 11)
- macOS: `xcode-select --install`
- Ubuntu 24.04:
  `sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev libayatana-appindicator3-dev libxdo-dev libssl-dev build-essential`

## 2. Run in development

    npm install
    npm run tauri dev

The first Rust compile takes several minutes.

## 3. Build a release

    npm run tauri build

The binary is in `src-tauri/target/release/`, installers in `src-tauri/target/release/bundle/`.
Build on each OS you want to ship to. To build only one Linux package: `npm run tauri build -- -b deb`.

## Tests

    cd src-tauri && cargo test     # run `npm run build` once first

## File structure

    index.html                    UI markup
    src/main.ts                   views, cards, menu, IPC calls
    src/style.css                 dark grid theme
    src-tauri/
      Cargo.toml
      tauri.conf.json             window, CSP, bundling
      capabilities/default.json   webview permissions
      src/main.rs                 entry point
      src/lib.rs                  Tauri commands
      src/youtube.rs              search, channel resolution, RSS + fallback
      src/player.rs               mpv launch
      src/tools.rs                binary lookup, process runner, health check
      src/store.rs                JSON store

## Design notes

- **Permissions:** processes, HTTP and files are all handled in Rust, which capabilities do not restrict.
  The webview therefore gets no `shell`, `http` or `fs` plugin, only core APIs and clipboard write.
- **Data:** `data.json` in the app data directory (Linux: `~/.local/share/dev.ytlite.desktop/`).
- **Feed:** if a channel's RSS request fails, `yt-dlp` lists its latest 15 videos instead (max 2 processes at once).
- **mpv format:** `bestvideo[height<=N]+bestaudio/best[height<=N]/best`, so the fallback respects the cap too.
- **Audio only** opens a small mpv window, so you can pause or close it.
- **Extra flags:** one per line, `--name=value`, no shell quoting.
- **Update yt-dlp** (`-U`) works for the standalone binary. Use your package manager for brew, pipx, apt or winget installs.

## Memory

mpv and yt-dlp only run when needed, but Tauri still uses the system webview, which is most of the app's RAM.
On Linux, starting with `WEBKIT_DISABLE_COMPOSITING_MODE=1` can lower it considerably.
