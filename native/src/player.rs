//! Launching mpv as a detached process, plus optional sleep-watcher mode.

use crate::{store::Settings, tools, youtube};
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

pub const WATCH_FLAG: &str = "--watch-mpv";

static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct LaunchedMpv {
    pub pid: u32,
    pub log_path: PathBuf,
}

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

pub fn ytdl_raw_options(settings: &Settings) -> Vec<String> {
    // Prefer IPv4: Python/yt-dlp can stall 30s+ on broken or throttled IPv6 routes on Windows.
    let mut opts = vec!["force-ipv4=".to_string()];
    match settings.cookies_source.as_str() {
        "firefox" | "edge" | "chrome" | "brave" => {
            opts.push(format!("cookies-from-browser={}", settings.cookies_source));
        }
        "file" if !settings.cookies_file.is_empty() => {
            let p = settings.cookies_file.replace('\\', "/");
            if p.contains([',', ' ', ';', '=']) {
                opts.push(format!("cookies=%{}%{p}", p.len()));
            } else {
                opts.push(format!("cookies={p}"));
            }
        }
        _ => {}
    }
    opts
}

pub fn mpv_args(
    settings: &Settings,
    video_id: &str,
    audio_only: bool,
    is_live: bool,
    watch_later_dir: Option<&Path>,
) -> Vec<String> {
    let format = if audio_only {
        "bestaudio/best".to_string()
    } else if settings.max_res == "best" {
        "bestvideo+bestaudio/best".to_string()
    } else {
        let h = &settings.max_res;
        format!("bestvideo[height<={h}]+bestaudio/best[height<={h}]/best")
    };
    let mut args = vec!["--hwdec=auto".to_string(), format!("--ytdl-format={format}")];
    if settings.cache_mb > 0 {
        let back_mb = (settings.cache_mb / 3).max(4);
        args.push(format!("--demuxer-max-bytes={}MiB", settings.cache_mb));
        args.push(format!("--demuxer-max-back-bytes={back_mb}MiB"));
    }
    if is_live {
        // Never resume or save watch-later timestamps on livestreams (expired HLS segments stall playback).
        args.push("--no-resume-playback".into());
        args.push("--demuxer-seekable-cache=yes".into());
    } else if settings.resume_playback {
        args.push("--save-position-on-quit".into());
        if let Some(dir) = watch_later_dir {
            args.push(format!("--watch-later-directory={}", dir.display()));
        }
    }
    if !settings.ytdlp_path.is_empty() {
        args.push(format!(
            "--script-opts-append=ytdl_hook-ytdl_path={}",
            mpv_kv_value(&settings.ytdlp_path)
        ));
    }
    for raw in ytdl_raw_options(settings) {
        args.push(format!("--ytdl-raw-options-append={raw}"));
    }
    if audio_only {
        args.push("--no-video".into());
        args.push("--force-window=yes".into());
    }
    args.extend(settings.extra_mpv_flags.iter().cloned());
    args.push("--".into());
    args.push(youtube::watch_url(video_id));
    args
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

fn spawn_mpv_process(
    settings: &Settings,
    log_dir: &Path,
    video_id: &str,
    audio_only: bool,
    is_live: bool,
) -> Result<(std::process::Child, PathBuf), String> {
    let mpv = tools::resolve("mpv", &settings.mpv_path)?;
    if !settings.ytdlp_path.is_empty() {
        tools::resolve("yt-dlp", &settings.ytdlp_path)?;
    }
    fs::create_dir_all(log_dir).map_err(|e| e.to_string())?;
    let watch_later = log_dir.join("watch_later");
    if settings.resume_playback && !is_live {
        let _ = fs::create_dir_all(&watch_later);
    }
    let log_path = unique_log_path(log_dir, video_id);
    let log = fs::File::create(&log_path).map_err(|e| e.to_string())?;

    let mut cmd = Command::new(&mpv);
    cmd.args(mpv_args(
        settings,
        video_id,
        audio_only,
        is_live,
        (settings.resume_playback && !is_live).then_some(watch_later.as_path()),
    ))
        .env("PATH", tools::child_path())
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_0008 | 0x0000_0200);

    let child = cmd.spawn().map_err(|e| format!("Could not start mpv: {e}"))?;
    Ok((child, log_path))
}

/// Launch mpv and wait for it in a background thread inside this process.
pub fn launch(
    settings: &Settings,
    log_dir: PathBuf,
    video_id: &str,
    title: String,
    audio_only: bool,
    is_live: bool,
    on_fail: impl FnOnce(String, String) + Send + 'static,
) -> Result<(), String> {
    let (mut child, log_path) = spawn_mpv_process(settings, &log_dir, video_id, audio_only, is_live)?;
    std::thread::spawn(move || {
        let Ok(status) = child.wait() else { return };
        if matches!(status.code(), Some(1..=3)) {
            on_fail(title, log_tail(&log_path));
        }
        let _ = fs::remove_file(&log_path);
    });
    Ok(())
}

/// Launch mpv detached and return its PID and log path so a tiny watcher can wait on it.
pub fn launch_detached(
    settings: &Settings,
    log_dir: &Path,
    video_id: &str,
    audio_only: bool,
    is_live: bool,
) -> Result<LaunchedMpv, String> {
    let (child, log_path) = spawn_mpv_process(settings, log_dir, video_id, audio_only, is_live)?;
    Ok(LaunchedMpv {
        pid: child.id(),
        log_path,
    })
}

/// Spawn a lightweight copy of this executable with `--watch-mpv` (no window, no wgpu, ~2 MB RAM).
pub fn spawn_watcher(
    launched: &LaunchedMpv,
    cache_dir: &Path,
    title: &str,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Cannot locate executable: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(WATCH_FLAG)
        .arg(launched.pid.to_string())
        .arg(&launched.log_path)
        .arg(cache_dir)
        .arg(title)
        .env("PATH", tools::child_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_0008 | 0x0000_0200);
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not start sleep watcher: {e}"))
}

/// Headless watcher entrypoint: waits for `pid` to exit, saves any error, and reopens the GUI.
pub fn run_watcher(args: &[String]) {
    if args.len() < 4 {
        return;
    }
    let Ok(pid) = args[0].parse::<u32>() else { return };
    let log_path = PathBuf::from(&args[1]);
    let cache_dir = PathBuf::from(&args[2]);
    let title = &args[3];

    let exit_code = wait_for_pid(pid);
    if matches!(exit_code, Some(1..=3)) {
        let tail = log_tail(&log_path);
        let lines: Vec<&str> = tail.lines().collect();
        let start = lines.len().saturating_sub(3);
        let reason = lines[start..].join(" ");
        let msg = format!("Could not play “{title}”. Try updating yt-dlp. {reason}");
        let _ = fs::create_dir_all(&cache_dir);
        let _ = fs::write(cache_dir.join("last_error.txt"), msg);
    }
    let _ = fs::remove_file(&log_path);

    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = Command::new(exe);
        cmd.env("PATH", tools::child_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_0008 | 0x0000_0200);
        let _ = cmd.spawn();
    }
}

#[cfg(windows)]
fn wait_for_pid(pid: u32) -> Option<i32> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const INFINITE: u32 = 0xFFFF_FFFF;

    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(handle: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    unsafe {
        let handle = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        WaitForSingleObject(handle, INFINITE);
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        if ok != 0 { Some(code as i32) } else { None }
    }
}

#[cfg(not(windows))]
fn wait_for_pid(pid: u32) -> Option<i32> {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    while proc_path.exists() {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_args() {
        let mut s = Settings::default();
        let a = mpv_args(&s, "dQw4w9WgXcQ", false, false, Some(Path::new("/wl")));
        assert!(a.contains(&"--ytdl-format=bestvideo[height<=1080]+bestaudio/best[height<=1080]/best".into()));
        assert!(a.contains(&"--demuxer-max-bytes=24MiB".into()));
        assert!(a.contains(&"--demuxer-max-back-bytes=8MiB".into()));
        assert!(a.contains(&"--save-position-on-quit".into()));
        assert!(a.contains(&"--watch-later-directory=/wl".into()));
        assert!(!a.contains(&"--no-video".into()));

        let live = mpv_args(&s, "rFZHOHl-L8A", false, true, Some(Path::new("/wl")));
        assert!(live.contains(&"--no-resume-playback".into()));
        assert!(!live.contains(&"--save-position-on-quit".into()));

        s.cache_mb = 0;
        s.resume_playback = false;
        s.max_res = "best".into();
        s.ytdlp_path = "/x/yt-dlp".into();
        s.extra_mpv_flags = vec!["--keep-open=yes".into()];
        let a = mpv_args(&s, "dQw4w9WgXcQ", true, false, None);
        assert!(!a.iter().any(|x| x.starts_with("--demuxer-max-bytes=")));
        assert!(!a.contains(&"--save-position-on-quit".into()));
        assert!(a.contains(&"--no-video".into()));
        assert!(a.contains(&"--script-opts-append=ytdl_hook-ytdl_path=/x/yt-dlp".into()));
        assert_eq!(a[a.len() - 2], "--");

        s.ytdlp_path = "/a,b/yt-dlp".into();
        let a = mpv_args(&s, "dQw4w9WgXcQ", false, false, None);
        assert!(a.contains(&"--script-opts-append=ytdl_hook-ytdl_path=%11%/a,b/yt-dlp".into()));

        let p1 = unique_log_path(Path::new("/tmp"), "dQw4w9WgXcQ");
        let p2 = unique_log_path(Path::new("/tmp"), "dQw4w9WgXcQ");
        assert_ne!(p1, p2);

        assert!(a.contains(&"--ytdl-raw-options-append=force-ipv4=".into()));
        s.cookies_source = "firefox".into();
        let raw = ytdl_raw_options(&s);
        assert_eq!(raw, vec!["force-ipv4=", "cookies-from-browser=firefox"]);
    }
}
