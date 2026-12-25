//! Launching mpv as a detached process.

use crate::{store::Settings, tools, youtube};
use serde::Serialize;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};
use tauri::{AppHandle, Emitter};

static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_log_path(log_dir: &Path, video_id: &str) -> PathBuf {
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    log_dir.join(format!("mpv-{video_id}-{}-{seq}.log", std::process::id()))
}

fn mpv_kv_value(val: &str) -> String {
    // mpv's --script-opts-append splits options on ','; %len%value quotes it verbatim.
    if val.contains(',') {
        format!("%{}%{val}", val.len())
    } else {
        val.to_string()
    }
}

pub fn mpv_args(settings: &Settings, video_id: &str, audio_only: bool) -> Vec<String> {
    let format = if audio_only {
        "bestaudio/best".to_string()
    } else if settings.max_res == "best" {
        "bestvideo+bestaudio/best".to_string()
    } else {
        let h = &settings.max_res;
        format!("bestvideo[height<={h}]+bestaudio/best[height<={h}]/best")
    };
    let mut args = vec!["--hwdec=auto".to_string(), format!("--ytdl-format={format}")];
    // mpv looks up yt-dlp on its own, so a custom path has to be passed through.
    if !settings.ytdlp_path.is_empty() {
        args.push(format!(
            "--script-opts-append=ytdl_hook-ytdl_path={}",
            mpv_kv_value(&settings.ytdlp_path)
        ));
    }
    if audio_only {
        // Without a window there would be no way to pause or stop a detached player.
        args.push("--no-video".into());
        args.push("--force-window=yes".into());
    }
    args.extend(settings.extra_mpv_flags.iter().cloned());
    args.push("--".into());
    args.push(youtube::watch_url(video_id));
    args
}

#[derive(Serialize, Clone)]
struct PlaybackFailed {
    title: String,
    message: String,
}

fn log_tail(path: &Path) -> String {
    let mut text = Vec::new();
    if let Ok(mut f) = fs::File::open(path) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(1500)));
        let _ = f.read_to_end(&mut text);
    }
    String::from_utf8_lossy(&text).trim().to_string()
}

pub fn launch(
    app: AppHandle,
    settings: &Settings,
    log_dir: PathBuf,
    video_id: &str,
    title: String,
    audio_only: bool,
) -> Result<(), String> {
    let mpv = tools::resolve("mpv", &settings.mpv_path)?;
    if !settings.ytdlp_path.is_empty() {
        tools::resolve("yt-dlp", &settings.ytdlp_path)?;
    }
    fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = unique_log_path(&log_dir, video_id);
    let log = fs::File::create(&log_path).map_err(|e| e.to_string())?;

    let mut cmd = Command::new(&mpv);
    cmd.args(mpv_args(settings, video_id, audio_only))
        .env("PATH", tools::child_path())
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    // Own process group, so closing the app (or Ctrl+C in dev) leaves playback running.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_0008 | 0x0000_0200);

    let mut child = cmd.spawn().map_err(|e| format!("Could not start mpv: {e}"))?;

    // Reap the child (no zombies) and report playback errors. The thread just sleeps.
    std::thread::spawn(move || {
        let Ok(status) = child.wait() else { return };
        // mpv: 1 = bad options/init, 2 and 3 = file(s) could not be played.
        if matches!(status.code(), Some(1..=3)) {
            let _ = app.emit("playback-failed", PlaybackFailed { title, message: log_tail(&log_path) });
        }
        let _ = fs::remove_file(&log_path);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_args() {
        let mut s = Settings::default();
        let a = mpv_args(&s, "dQw4w9WgXcQ", false);
        assert!(a.contains(&"--ytdl-format=bestvideo[height<=1080]+bestaudio/best[height<=1080]/best".into()));
        assert!(!a.contains(&"--no-video".into()));
        s.max_res = "best".into();
        s.ytdlp_path = "/x/yt-dlp".into();
        s.extra_mpv_flags = vec!["--keep-open=yes".into()];
        let a = mpv_args(&s, "dQw4w9WgXcQ", true);
        assert!(a.contains(&"--no-video".into()));
        assert!(a.contains(&"--script-opts-append=ytdl_hook-ytdl_path=/x/yt-dlp".into()));
        assert_eq!(a[a.len() - 2], "--");

        s.ytdlp_path = "/a,b/yt-dlp".into();
        let a = mpv_args(&s, "dQw4w9WgXcQ", false);
        assert!(a.contains(&"--script-opts-append=ytdl_hook-ytdl_path=%11%/a,b/yt-dlp".into()));

        let p1 = unique_log_path(Path::new("/tmp"), "dQw4w9WgXcQ");
        let p2 = unique_log_path(Path::new("/tmp"), "dQw4w9WgXcQ");
        assert_ne!(p1, p2);
    }
}
