//! Dependency detection and live-progress installation (Windows winget + direct download fallback).

use crate::tools;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::sync::{atomic::AtomicBool, Arc};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolKind {
    YtDlp,
    Deno,
    Mpv,
}

impl ToolKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Deno => "deno",
            Self::Mpv => "mpv",
        }
    }

    pub fn purpose(self) -> &'static str {
        match self {
            Self::YtDlp => "YouTube search & stream URL extraction",
            Self::Deno => "JavaScript runtime required by yt-dlp",
            Self::Mpv => "Hardware-accelerated video & audio player",
        }
    }

    #[cfg(windows)]
    fn winget_id(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp.yt-dlp",
            Self::Deno => "DenoLand.Deno",
            Self::Mpv => "shinchiro.mpv",
        }
    }

    #[cfg(windows)]
    fn is_portable(self) -> bool {
        matches!(self, Self::YtDlp | Self::Deno)
    }

    pub fn manual_instructions(self) -> &'static str {
        match self {
            Self::YtDlp => {
                if cfg!(windows) {
                    "winget install yt-dlp.yt-dlp"
                } else if cfg!(target_os = "macos") {
                    "brew install yt-dlp"
                } else {
                    "pipx install \"yt-dlp[default]\""
                }
            }
            Self::Deno => {
                if cfg!(windows) {
                    "winget install DenoLand.Deno"
                } else if cfg!(target_os = "macos") {
                    "brew install deno"
                } else {
                    "Install from https://docs.deno.com"
                }
            }
            Self::Mpv => {
                if cfg!(windows) {
                    "winget install shinchiro.mpv"
                } else if cfg!(target_os = "macos") {
                    "brew install mpv"
                } else {
                    "sudo apt install mpv"
                }
            }
        }
    }
}

pub enum InstallEvent {
    Status(String),
    Line(String),
    Progress(Option<f32>),
}

pub struct InstallOutcome {
    pub success: bool,
    pub cancelled: bool,
}

#[cfg(windows)]
pub fn has_installer() -> bool {
    tools::resolve("winget", "").is_ok()
}

#[cfg(not(windows))]
pub fn has_installer() -> bool {
    false
}

#[cfg(windows)]
fn is_elevated() -> bool {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            desired_access: u32,
            token_handle: *mut *mut std::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut std::ffi::c_void,
            token_info_class: u32,
            token_info: *mut std::ffi::c_void,
            token_info_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    unsafe {
        let mut token: *mut std::ffi::c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev = TokenElevation {
            token_is_elevated: 0,
        };
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TOKEN_ELEVATION_CLASS,
            (&mut elev as *mut TokenElevation).cast(),
            std::mem::size_of::<TokenElevation>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elev.token_is_elevated != 0
    }
}

#[cfg(windows)]
fn is_spinner_or_noise(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    matches!(t, "-" | "\\" | "|" | "/")
        || t.chars()
            .all(|c| matches!(c, '█' | '▒' | '░' | '▓' | '■' | '□' | ' ' | '\t'))
}

#[cfg(windows)]
fn parse_winget_progress(line: &str) -> Option<f32> {
    // Winget prints e.g. "12.5 MB / 48.0 MB" or "42%".
    if let Some(idx) = line.find('%') {
        let prefix = line[..idx].trim();
        let num_str: String = prefix
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(pct) = num_str.parse::<f32>() {
            if (0.0..=100.0).contains(&pct) {
                return Some(pct / 100.0);
            }
        }
    }
    if let Some((left, right)) = line.split_once('/') {
        let parse_mb = |s: &str| -> Option<f32> {
            let mut parts = s.trim().split_whitespace().rev();
            let unit = parts.next()?.to_ascii_uppercase();
            let val = parts.next()?.parse::<f32>().ok()?;
            let mult = match unit.as_str() {
                "B" => 1.0 / (1024.0 * 1024.0),
                "KB" | "KIB" => 1.0 / 1024.0,
                "MB" | "MIB" => 1.0,
                "GB" | "GIB" => 1024.0,
                _ => return None,
            };
            Some(val * mult)
        };
        let cur = parse_mb(left)?;
        let tot = parse_mb(right)?;
        if tot > 0.0 && cur <= tot * 1.05 {
            return Some((cur / tot).clamp(0.0, 1.0));
        }
    }
    None
}

#[cfg(windows)]
fn stream_command(
    bin: &std::path::Path,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    emit: &(dyn Fn(InstallEvent) + Send + Sync),
) -> Result<bool, String> {
    use std::{
        io::Read,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        time::Duration,
    };

    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("PATH", tools::child_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start {}: {e}", bin.display()))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (line_tx, line_rx) = std::sync::mpsc::channel::<(bool, String)>();

    let spawn_reader = |pipe: Option<Box<dyn Read + Send>>, is_cr_noisy: bool, tx: std::sync::mpsc::Sender<(bool, String)>| {
        let Some(mut reader) = pipe else { return None };
        Some(std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let mut acc = Vec::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if b == b'\n' || b == b'\r' {
                                if !acc.is_empty() {
                                    let text = String::from_utf8_lossy(&acc).trim().to_string();
                                    acc.clear();
                                    if !text.is_empty() && (!is_cr_noisy || !is_spinner_or_noise(&text)) {
                                        let _ = tx.send((b == b'\r', text));
                                    }
                                }
                            } else {
                                acc.push(b);
                            }
                        }
                    }
                }
            }
            if !acc.is_empty() {
                let text = String::from_utf8_lossy(&acc).trim().to_string();
                if !text.is_empty() && !is_spinner_or_noise(&text) {
                    let _ = tx.send((false, text));
                }
            }
        }))
    };

    let t1 = spawn_reader(stdout.map(|s| Box::new(s) as Box<dyn Read + Send>), true, line_tx.clone());
    let t2 = spawn_reader(stderr.map(|s| Box::new(s) as Box<dyn Read + Send>), true, line_tx);

    let mut last_status = String::new();
    let exit_ok = loop {
        while let Ok((is_cr, line)) = line_rx.try_recv() {
            if let Some(p) = parse_winget_progress(&line) {
                emit(InstallEvent::Progress(Some(p)));
                if line != last_status {
                    emit(InstallEvent::Status(line.clone()));
                    last_status = line;
                }
            } else if is_cr {
                if line != last_status {
                    emit(InstallEvent::Status(line.clone()));
                    last_status = line;
                }
            } else {
                emit(InstallEvent::Line(line.clone()));
                emit(InstallEvent::Status(line));
            }
        }

        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(t) = t1 { let _ = t.join(); }
            if let Some(t) = t2 { let _ = t.join(); }
            return Ok(false);
        }

        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => return Err(format!("Failed while waiting for installer: {e}")),
        }
    };

    if let Some(t) = t1 { let _ = t.join(); }
    if let Some(t) = t2 { let _ = t.join(); }
    while let Ok((is_cr, line)) = line_rx.try_recv() {
        if !is_cr {
            emit(InstallEvent::Line(line));
        }
    }
    Ok(exit_ok)
}

pub async fn install_tools(
    kinds: Vec<ToolKind>,
    cancel: Arc<AtomicBool>,
    emit: impl Fn(InstallEvent) + Send + Sync + 'static,
) -> InstallOutcome {
    #[cfg(windows)]
    {
        let winget = match tools::resolve("winget", "") {
            Ok(bin) => bin,
            Err(_) => {
                emit(InstallEvent::Line(
                    "winget was not found on this system. Try 'Direct download (yt-dlp + deno)' below or install 'App Installer' from the Microsoft Store.".into(),
                ));
                return InstallOutcome {
                    success: false,
                    cancelled: false,
                };
            }
        };

        let elevated = is_elevated();
        let total = kinds.len();
        emit(InstallEvent::Line(if elevated {
            "Running as administrator — using machine scope for portable packages.".into()
        } else {
            "Using Windows Package Manager (winget)…".into()
        }));

        let emit = Arc::new(emit);
        let mut all_ok = true;
        let mut cancelled = false;

        for (idx, kind) in kinds.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                emit(InstallEvent::Line("Cancelled by user.".into()));
                cancelled = true;
                break;
            }
            // Re-check before installing: yt-dlp pulls Deno in as a dependency on Windows.
            if tools::resolve(kind.display_name(), "").is_ok() {
                emit(InstallEvent::Line(format!(
                    "✓ {} is already installed (skipping).",
                    kind.display_name()
                )));
                continue;
            }

            let step = format!(
                "[{}/{}] Installing {} ({})…",
                idx + 1,
                total,
                kind.display_name(),
                kind.winget_id()
            );
            emit(InstallEvent::Progress(None));
            emit(InstallEvent::Status(step.clone()));
            emit(InstallEvent::Line(format!("\n=== {step} ===")));

            let mut args = vec![
                "install".to_string(),
                "--exact".to_string(),
                "--id".to_string(),
                kind.winget_id().to_string(),
                "--source".to_string(),
                "winget".to_string(),
                "--accept-package-agreements".to_string(),
                "--accept-source-agreements".to_string(),
                "--disable-interactivity".to_string(),
            ];
            if elevated && kind.is_portable() {
                args.push("--scope".to_string());
                args.push("machine".to_string());
            }

            let winget_clone = winget.clone();
            let cancel_clone = cancel.clone();
            let emit_clone = emit.clone();
            let res = tokio::task::spawn_blocking(move || {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                stream_command(&winget_clone, &refs, &cancel_clone, emit_clone.as_ref())
            })
            .await;

            if cancel.load(Ordering::Relaxed) {
                emit(InstallEvent::Line("Cancelled by user.".into()));
                cancelled = true;
                break;
            }

            match res {
                Ok(Ok(true)) => {
                    emit(InstallEvent::Progress(Some(1.0)));
                    emit(InstallEvent::Line(format!(
                        "✓ {} installed.",
                        kind.display_name()
                    )));
                }
                Ok(Ok(false)) => {
                    all_ok = false;
                    emit(InstallEvent::Line(format!(
                        "✗ Failed to install {}.",
                        kind.display_name()
                    )));
                }
                Ok(Err(e)) => {
                    all_ok = false;
                    emit(InstallEvent::Line(format!("✗ {e}")));
                }
                Err(e) => {
                    all_ok = false;
                    emit(InstallEvent::Line(format!("✗ Installer task error: {e}")));
                }
            }
        }

        InstallOutcome {
            success: all_ok && !cancelled,
            cancelled,
        }
    }

    #[cfg(not(windows))]
    {
        let _ = cancel;
        emit(InstallEvent::Line(
            "Automatic installation is currently built for Windows (winget). Run these commands manually:".into(),
        ));
        for kind in kinds {
            emit(InstallEvent::Line(format!(
                "  • {}: {}",
                kind.display_name(),
                kind.manual_instructions()
            )));
        }
        InstallOutcome {
            success: false,
            cancelled: false,
        }
    }
}

/// Direct-download fallback for standalone yt-dlp and Deno with live byte progress.
pub async fn direct_download_tools(
    http: &reqwest::Client,
    kinds: Vec<ToolKind>,
    cancel: Arc<AtomicBool>,
    emit: impl Fn(InstallEvent) + Send + Sync + 'static,
) -> InstallOutcome {
    #[cfg(windows)]
    {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            emit(InstallEvent::Line("LOCALAPPDATA is not set.".into()));
            return InstallOutcome {
                success: false,
                cancelled: false,
            };
        };
        let bin_dir = std::path::PathBuf::from(local)
            .join("dev.ytlite.desktop")
            .join("bin");
        if let Err(e) = std::fs::create_dir_all(&bin_dir) {
            emit(InstallEvent::Line(format!(
                "Could not create {}: {e}",
                bin_dir.display()
            )));
            return InstallOutcome {
                success: false,
                cancelled: false,
            };
        }

        emit(InstallEvent::Line(format!(
            "Direct download folder: {}",
            bin_dir.display()
        )));

        let mut all_ok = true;
        let mut cancelled = false;

        for kind in kinds {
            if cancel.load(Ordering::Relaxed) {
                emit(InstallEvent::Line("Cancelled by user.".into()));
                cancelled = true;
                break;
            }
            if tools::resolve(kind.display_name(), "").is_ok() {
                emit(InstallEvent::Line(format!(
                    "✓ {} is already available.",
                    kind.display_name()
                )));
                continue;
            }
            match kind {
                ToolKind::YtDlp => {
                    let dest = bin_dir.join("yt-dlp.exe");
                    emit(InstallEvent::Line("\nDownloading yt-dlp.exe…".into()));
                    match download_file_with_progress(
                        http,
                        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
                        &dest,
                        "yt-dlp.exe",
                        &cancel,
                        &emit,
                    )
                    .await
                    {
                        Ok(true) => emit(InstallEvent::Line("✓ yt-dlp.exe downloaded.".into())),
                        Ok(false) => {
                            cancelled = true;
                            break;
                        }
                        Err(e) => {
                            all_ok = false;
                            emit(InstallEvent::Line(format!("✗ yt-dlp download failed: {e}")));
                        }
                    }
                }
                ToolKind::Deno => {
                    let zip_path = bin_dir.join("deno.zip");
                    emit(InstallEvent::Line("\nDownloading Deno zip…".into()));
                    match download_file_with_progress(
                        http,
                        "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip",
                        &zip_path,
                        "deno.zip",
                        &cancel,
                        &emit,
                    )
                    .await
                    {
                        Ok(true) => {
                            emit(InstallEvent::Progress(None));
                            emit(InstallEvent::Status("Extracting deno.zip…".into()));
                            emit(InstallEvent::Line("Extracting deno.zip…".into()));
                            let cmd = format!(
                                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                                zip_path.display().to_string().replace('\'', "''"),
                                bin_dir.display().to_string().replace('\'', "''")
                            );
                            let ps = tools::resolve("powershell", "")
                                .unwrap_or_else(|_| "powershell".into());
                            let res = tools::run(&ps, &["-NoProfile", "-Command", &cmd], 120).await;
                            let _ = std::fs::remove_file(&zip_path);
                            match res {
                                Ok(out) if out.success && bin_dir.join("deno.exe").is_file() => {
                                    emit(InstallEvent::Progress(Some(1.0)));
                                    emit(InstallEvent::Line(
                                        "✓ deno.exe downloaded and extracted.".into(),
                                    ));
                                }
                                Ok(out) => {
                                    all_ok = false;
                                    emit(InstallEvent::Line(format!(
                                        "✗ Could not extract deno.zip: {}",
                                        out.error_line()
                                    )));
                                }
                                Err(e) => {
                                    all_ok = false;
                                    emit(InstallEvent::Line(format!(
                                        "✗ Could not extract deno.zip: {e}"
                                    )));
                                }
                            }
                        }
                        Ok(false) => {
                            cancelled = true;
                            break;
                        }
                        Err(e) => {
                            all_ok = false;
                            emit(InstallEvent::Line(format!("✗ Deno download failed: {e}")));
                        }
                    }
                }
                ToolKind::Mpv => {
                    all_ok = false;
                    emit(InstallEvent::Line(
                        "• mpv has no single-file direct link; install it from https://mpv.io/installation/ (or set its path under Settings).".into(),
                    ));
                }
            }
        }

        InstallOutcome {
            success: all_ok && !cancelled,
            cancelled,
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (http, kinds, cancel);
        emit(InstallEvent::Line(
            "Direct download is currently built for Windows. Please install using your package manager.".into(),
        ));
        InstallOutcome {
            success: false,
            cancelled: false,
        }
    }
}

#[cfg(windows)]
async fn download_file_with_progress(
    http: &reqwest::Client,
    url: &str,
    dest: &std::path::Path,
    label: &str,
    cancel: &Arc<AtomicBool>,
    emit: &(dyn Fn(InstallEvent) + Send + Sync),
) -> Result<bool, String> {
    use std::io::Write;
    let mut resp = http
        .get(url)
        .timeout(std::time::Duration::from_secs(300))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;

    let total = resp.content_length();
    let tmp = dest.with_extension("download");
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut received: u64 = 0;
    let mut last_pct: i32 = -1;

    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&tmp);
            return Ok(false);
        }
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        received += chunk.len() as u64;
        if let Some(tot) = total {
            if tot > 0 {
                let frac = (received as f32 / tot as f32).clamp(0.0, 1.0);
                let pct = (frac * 100.0) as i32;
                if pct != last_pct {
                    last_pct = pct;
                    emit(InstallEvent::Progress(Some(frac)));
                    emit(InstallEvent::Status(format!(
                        "Downloading {label}: {:.1} / {:.1} MiB ({pct}%)",
                        received as f64 / (1024.0 * 1024.0),
                        tot as f64 / (1024.0 * 1024.0)
                    )));
                }
            }
        } else {
            emit(InstallEvent::Status(format!(
                "Downloading {label}: {:.1} MiB…",
                received as f64 / (1024.0 * 1024.0)
            )));
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Open a URL in the default browser (used for mpv.io fallback instructions).
pub fn open_url(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn parses_winget_progress_lines() {
        assert_eq!(parse_winget_progress("42%"), Some(0.42));
        assert_eq!(parse_winget_progress("12.5 MB / 50.0 MB"), Some(0.25));
        assert_eq!(parse_winget_progress("Downloading..."), None);
        assert!(is_spinner_or_noise("\\"));
        assert!(is_spinner_or_noise("   "));
        assert!(!is_spinner_or_noise("Found yt-dlp"));
    }
}
