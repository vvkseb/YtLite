//! JSON persistence in the app data directory.

use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, sync::Mutex};

const HISTORY_LIMIT: usize = 1000;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub channel_id: Option<String>,
    pub duration: Option<f64>,
    pub view_count: Option<u64>,
    /// Unix seconds.
    pub published: Option<i64>,
    pub thumbnail: String,
    pub is_live: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub channel_id: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub video: Video,
    pub watched_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub ytdlp_path: String,
    pub mpv_path: String,
    /// "720" | "1080" | "1440" | "2160" | "best"
    pub max_res: String,
    /// Ahead-buffer cache in MiB (`0` leaves mpv's own default).
    pub cache_mb: u32,
    /// Exit the GUI while mpv runs and reopen automatically when mpv closes.
    pub sleep_when_playing: bool,
    /// Save playback position on quit so long videos resume where you left off.
    pub resume_playback: bool,
    /// Graphics backend on Windows: "dx12" (default) | "gl" (lower RAM on older Intel GPUs).
    pub renderer: String,
    /// Optional yt-dlp cookies source: "" | "firefox" | "edge" | "chrome" | "brave" | "file"
    pub cookies_source: String,
    /// Path to a Netscape-format cookies.txt file when `cookies_source == "file"`.
    pub cookies_file: String,
    pub extra_mpv_flags: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ytdlp_path: String::new(),
            mpv_path: String::new(),
            max_res: "1080".into(),
            cache_mb: 24,
            sleep_when_playing: true,
            resume_playback: true,
            renderer: "dx12".into(),
            cookies_source: String::new(),
            cookies_file: String::new(),
            extra_mpv_flags: Vec::new(),
        }
    }
}

impl Settings {
    pub fn validated(mut self) -> Result<Self, String> {
        if !["720", "1080", "1440", "2160", "best"].contains(&self.max_res.as_str()) {
            return Err("Unknown resolution".into());
        }
        if !["dx12", "gl"].contains(&self.renderer.as_str()) {
            return Err("Unknown renderer".into());
        }
        if !["", "firefox", "edge", "chrome", "brave", "file"].contains(&self.cookies_source.as_str()) {
            return Err("Unknown cookies source".into());
        }
        self.cookies_file = self.cookies_file.trim().into();
        if self.cookies_source == "file" && self.cookies_file.is_empty() {
            return Err("Choose a cookies.txt file or change YouTube cookies to None".into());
        }
        if self.cache_mb != 0 && !(4..=512).contains(&self.cache_mb) {
            return Err("Cache size must be 0 (mpv default) or between 4 and 512 MiB".into());
        }
        self.ytdlp_path = self.ytdlp_path.trim().into();
        self.mpv_path = self.mpv_path.trim().into();
        self.extra_mpv_flags = self
            .extra_mpv_flags
            .iter()
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .collect();
        // Anything not starting with "--" would be treated by mpv as a file to play.
        if let Some(bad) = self
            .extra_mpv_flags
            .iter()
            .find(|f| !f.starts_with("--") || f.len() < 3)
        {
            return Err(format!("mpv flags must look like --name=value (got \"{bad}\")"));
        }
        Ok(self)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Data {
    pub subscriptions: Vec<Subscription>,
    pub history: Vec<HistoryEntry>,
    pub bookmarks: Vec<Video>,
    pub settings: Settings,
}

impl Data {
    pub fn record_watch(&mut self, video: Video, now: i64) {
        self.history.retain(|h| h.video.id != video.id);
        self.history.insert(0, HistoryEntry { video, watched_at: now });
        self.history.truncate(HISTORY_LIMIT);
    }
}

pub struct Store {
    path: PathBuf,
    data: Mutex<Data>,
}

impl Store {
    pub fn load(dir: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let path = dir.join("data.json");
        let data = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(data) => data,
                Err(e) => {
                    // Keep the unreadable file so nothing is silently lost.
                    eprintln!("data.json is unreadable ({e}); moving it to data.json.bak");
                    fs::rename(&path, dir.join("data.json.bak"))?;
                    Data::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, data: Mutex::new(data) })
    }

    pub fn snapshot(&self) -> Data {
        self.data.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Apply a change and persist it. Memory is only updated if the write succeeds.
    pub fn update<T>(&self, change: impl FnOnce(&mut Data) -> T) -> Result<T, String> {
        self.try_update(|d| Ok(change(d)))
    }

    /// Like `update`, but skips serializing and writing if `change` returns `Err`.
    pub fn try_update<T>(
        &self,
        change: impl FnOnce(&mut Data) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self.data.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        let out = change(&mut next)?;
        let json = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, json)
            .and_then(|_| fs::rename(&tmp, &self.path))
            .map_err(|e| format!("Could not save data: {e}"))?;
        *guard = next;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_dedupes_history() {
        let dir = std::env::temp_dir().join(format!("ytlite-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::load(dir.clone()).unwrap();
        for (id, t) in [("a", 1), ("b", 2), ("a", 3)] {
            let v = Video { id: id.into(), ..Default::default() };
            store.update(|d| d.record_watch(v, t)).unwrap();
        }
        let again = Store::load(dir.clone()).unwrap().snapshot();
        assert_eq!(again.history.len(), 2);
        assert_eq!(again.history[0].video.id, "a");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_bad_flags() {
        let s = Settings { extra_mpv_flags: vec!["file.mp4".into()], ..Default::default() };
        assert!(s.validated().is_err());
        let bad_cache = Settings { cache_mb: 2, ..Default::default() };
        assert!(bad_cache.validated().is_err());
        assert!(Settings { cache_mb: 0, ..Default::default() }.validated().is_ok());
        assert!(Settings { cache_mb: 24, ..Default::default() }.validated().is_ok());
    }

    #[test]
    fn try_update_skips_write_on_err() {
        let dir = std::env::temp_dir().join(format!("ytlite-store-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::load(dir.clone()).unwrap();
        let res: Result<(), String> = store.try_update(|_| Err("nope".into()));
        assert_eq!(res.unwrap_err(), "nope");
        assert!(!dir.join("data.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
