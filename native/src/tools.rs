//! Locating and running the external binaries.

use serde::Serialize;
use std::{env, ffi::OsString, path::PathBuf, process::Stdio, time::Duration};
use tokio::process::Command;

/// Directories GUI apps often miss (notably macOS apps started from Finder).
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    // Prefer bundled portable binaries right beside the executable (e.g. tools\yt-dlp.exe).
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            dirs.push(exe_dir.join("tools"));
            dirs.push(exe_dir.to_path_buf());
        }
    }
    if let Some(p) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&p));
    }
    if cfg!(unix) {
        dirs.push("/opt/homebrew/bin".into());
        dirs.push("/usr/local/bin".into());
        if let Some(home) = env::var_os("HOME") {
            let home = PathBuf::from(home);
            dirs.push(home.join(".local/bin"));
            dirs.push(home.join(".deno/bin"));
        }
    } else if cfg!(windows) {
        if let Some(profile) = env::var_os("USERPROFILE") {
            dirs.push(PathBuf::from(profile).join(".deno").join("bin"));
        }
        if let Some(local) = env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            dirs.push(local.join("dev.ytlite.desktop").join("bin"));
            dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
            dirs.push(local.join("Programs").join("MPV Player"));
            push_winget_ffmpeg_bins(&local.join("Microsoft").join("WinGet").join("Packages"), &mut dirs);
        }
        if let Some(pf) = env::var_os("ProgramFiles") {
            let pf = PathBuf::from(pf);
            dirs.push(pf.join("WinGet").join("Links"));
            dirs.push(pf.join("MPV Player"));
            push_winget_ffmpeg_bins(&pf.join("WinGet").join("Packages"), &mut dirs);
        }
    }
    dirs
}

#[cfg(windows)]
fn push_winget_ffmpeg_bins(packages_dir: &PathBuf, dirs: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(packages_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("yt-dlp.FFmpeg") {
            continue;
        }
        let Ok(sub) = std::fs::read_dir(entry.path()) else { continue };
        for child in sub.flatten() {
            let bin = child.path().join("bin");
            if bin.is_dir() {
                dirs.push(bin);
            }
        }
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn push_winget_ffmpeg_bins(_packages_dir: &PathBuf, _dirs: &mut Vec<PathBuf>) {}

/// PATH for child processes, so mpv can find yt-dlp and yt-dlp can find deno.
pub fn child_path() -> OsString {
    env::join_paths(search_dirs()).unwrap_or_else(|_| env::var_os("PATH").unwrap_or_default())
}

pub fn resolve(name: &str, custom: &str) -> Result<PathBuf, String> {
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("Custom {name} path does not exist: {custom}"))
        };
    }
    let candidates: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.cmd"), format!("{name}.bat")]
    } else {
        vec![name.to_string()]
    };
    search_dirs()
        .into_iter()
        .flat_map(|d| candidates.iter().map(move |file| d.join(file)).collect::<Vec<_>>())
        .find(|p| p.is_file())
        .ok_or_else(|| format!("{name} was not found in PATH"))
}

pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// The most useful line to show when a command fails.
    pub fn error_line(&self) -> String {
        self.stderr
            .lines()
            .rev()
            .find(|l| l.starts_with("ERROR"))
            .or_else(|| self.stderr.lines().rev().find(|l| !l.trim().is_empty()))
            .unwrap_or("command failed without an error message")
            .to_string()
    }
}

pub async fn run(bin: &PathBuf, args: &[&str], timeout_secs: u64) -> Result<Output, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("PATH", child_path())
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
        .await
        .map_err(|_| format!("{} timed out after {timeout_secs}s", bin.display()))?
        .map_err(|e| format!("Could not start {}: {e}", bin.display()))?;

    Ok(Output {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

#[derive(Serialize)]
pub struct ToolStatus {
    pub ok: bool,
    pub detail: String,
}

pub async fn check(name: &str, custom: &str) -> ToolStatus {
    let result = async {
        let bin = resolve(name, custom)?;
        let ver_flag = if name == "ffmpeg" { "-version" } else { "--version" };
        let out = run(&bin, &[ver_flag], 20).await?;
        if !out.success {
            return Err(out.error_line());
        }
        let version = out.stdout.lines().next().unwrap_or("").trim().to_string();
        Ok::<_, String>(format!("{version} ({})", bin.display()))
    }
    .await;
    match result {
        Ok(detail) => ToolStatus { ok: true, detail },
        Err(detail) => ToolStatus { ok: false, detail },
    }
}
