// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod csv_io;
mod embedded_player;
mod player;
mod setup;
mod store;
mod tools;
mod youtube;

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Frame, Id, Layout, Margin,
    RichText, Sense, Shape, Stroke, TextureHandle, TextureOptions, Vec2,
};
use serde::{Deserialize, Serialize};
use setup::{InstallEvent, ToolKind};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::{Data, Settings, Store, Subscription, Video};
use tokio::sync::Semaphore;

const APP_DIR_NAME: &str = "dev.ytlite.desktop";
const PAGE: usize = 48;
const SEARCH_STEP: usize = 24;
const CHANNEL_STEP: usize = 30;
const MAX_THUMBS: usize = 128;

const BG: Color32 = Color32::from_rgb(0x0f, 0x0f, 0x0f);
const SURFACE: Color32 = Color32::from_rgb(0x1c, 0x1c, 0x1c);
const HOVER: Color32 = Color32::from_rgb(0x2b, 0x2b, 0x2b);
const BORDER: Color32 = Color32::from_rgb(0x33, 0x33, 0x33);
const TEXT: Color32 = Color32::from_rgb(0xf1, 0xf1, 0xf1);
const MUTED: Color32 = Color32::from_rgb(0xa5, 0xa5, 0xa5);
const ACCENT: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);
const GREEN: Color32 = Color32::from_rgb(0x4a, 0xde, 0x80);
const WARN_BG: Color32 = Color32::from_rgb(0x3a, 0x2a, 0x0c);
const WARN_BORDER: Color32 = Color32::from_rgb(0x7a, 0x5a, 0x12);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum View {
    Home,
    Search,
    Channel,
    Player,
    History,
    Bookmarks,
    Subscriptions,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SearchSort {
    Relevance,
    Newest,
    MostViewed,
    Longest,
}

impl SearchSort {
    fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Relevance",
            Self::Newest => "Newest",
            Self::MostViewed => "Most viewed",
            Self::Longest => "Longest",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct SavedSession {
    view: View,
    prev_view: View,
    search_input: String,
    query: String,
    results: Vec<Video>,
    search_continuation: Option<String>,
    search_limit: usize,
    search_sort: SearchSort,
    hide_shorts: bool,
    channel_id: String,
    channel_title: String,
    channel_videos: Vec<Video>,
    channel_limit: usize,
    shown: usize,
}

impl Default for SavedSession {
    fn default() -> Self {
        Self {
            view: View::Home,
            prev_view: View::Home,
            search_input: String::new(),
            query: String::new(),
            results: Vec::new(),
            search_continuation: None,
            search_limit: SEARCH_STEP,
            search_sort: SearchSort::Relevance,
            hide_shorts: false,
            channel_id: String::new(),
            channel_title: String::new(),
            channel_videos: Vec::new(),
            channel_limit: CHANNEL_STEP,
            shown: PAGE,
        }
    }
}

struct Health {
    ytdlp: tools::ToolStatus,
    mpv: tools::ToolStatus,
    deno: tools::ToolStatus,
    ffmpeg: tools::ToolStatus,
}

enum Msg {
    Feed { generation: u64, feed: youtube::Feed },
    Search {
        seq: u64,
        limit: usize,
        append: bool,
        continuation: Option<String>,
        result: Result<Vec<Video>, String>,
    },
    Channel { seq: u64, result: Result<(String, Vec<Video>), String> },
    Subscribed { result: Result<Subscription, String> },
    Health(Health),
    InstallEvent(InstallEvent),
    InstallDone { success: bool, cancelled: bool },
    UpdateYtdlp { success: bool, output: String },
    Thumb { id: String, image: Option<ColorImage> },
    PlayResult { result: Result<Video, String> },
    SleepNow,
    Toast(String, u64),
}

enum PendingAction {
    Play(Video, bool),
    OpenChannel(String, String),
    CopyUrl(String),
    ToggleBookmark(Video),
    Subscribe(String),
    RemoveHistory(String),
}

struct ThumbCache {
    textures: HashMap<String, (TextureHandle, u64)>,
    order: VecDeque<String>,
    inflight: HashSet<String>,
    failed: HashSet<String>,
    current_frame: u64,
}

impl ThumbCache {
    fn new() -> Self {
        Self {
            textures: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashSet::new(),
            failed: HashSet::new(),
            current_frame: 0,
        }
    }

    fn begin_frame(&mut self) {
        self.current_frame = self.current_frame.wrapping_add(1);
    }

    fn get(&mut self, id: &str) -> Option<&TextureHandle> {
        let frame = self.current_frame;
        if let Some((handle, last_used)) = self.textures.get_mut(id) {
            *last_used = frame;
            return Some(handle);
        }
        None
    }

    fn insert(&mut self, ctx: &egui::Context, id: String, image: Option<ColorImage>) {
        self.inflight.remove(&id);
        let Some(img) = image else {
            self.failed.insert(id);
            return;
        };
        let handle = ctx.load_texture(format!("thumb:{id}"), img, TextureOptions::LINEAR);
        self.textures.insert(id.clone(), (handle, self.current_frame));
        self.order.retain(|x| x != &id);
        self.order.push_back(id);
        // Never evict textures rendered on screen during the current or previous frame.
        let min_keep = self.current_frame.saturating_sub(1);
        let mut attempts = self.order.len();
        while self.order.len() > MAX_THUMBS && attempts > 0 {
            attempts -= 1;
            let Some(old) = self.order.pop_front() else {
                break;
            };
            let is_visible = self
                .textures
                .get(&old)
                .is_some_and(|(_, used)| *used >= min_keep);
            if is_visible {
                self.order.push_back(old);
            } else {
                self.textures.remove(&old);
            }
        }
    }
}

struct YtLiteApp {
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    thumb_gate: Arc<Semaphore>,
    store: Arc<Store>,
    log_dir: PathBuf,
    data: Data,

    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,

    view: View,
    prev_view: View,
    shown: usize,
    scroll_top: bool,

    // Search
    search_input: String,
    focus_search: bool,
    query: String,
    results: Vec<Video>,
    search_continuation: Option<String>,
    search_limit: usize,
    search_sort: SearchSort,
    hide_shorts: bool,
    searching: bool,
    search_error: String,
    search_seq: u64,

    // Channel page
    channel_id: String,
    channel_title: String,
    channel_videos: Vec<Video>,
    channel_limit: usize,
    channel_loading: bool,
    channel_error: String,
    channel_seq: u64,

    // Feed
    feed: Option<youtube::Feed>,
    feed_loading: bool,
    feed_generation: u64,

    // Subscriptions
    sub_input: String,
    submitting_sub: bool,

    // Settings
    settings_max_res: String,
    settings_cache_mb: u32,
    settings_sleep: bool,
    settings_resume: bool,
    settings_renderer: String,
    settings_cookies_source: String,
    settings_cookies_file: String,
    settings_flags: String,
    settings_ytdlp: String,
    settings_mpv: String,
    health: Option<Health>,
    health_checking: bool,
    updating_ytdlp: bool,
    update_output: String,

    // First-run dependency setup modal
    setup_modal_open: bool,
    setup_prompted: bool,
    installing_deps: bool,
    install_failed: bool,
    install_status: String,
    install_progress: Option<f32>,
    install_started: Option<Instant>,
    install_cancel: Arc<AtomicBool>,
    install_log: String,

    // Thumbnails
    thumbs: ThumbCache,

    // Playback debounce, sleep & toast
    recently_launched: HashMap<(String, bool), Instant>,
    toast: Option<(String, Instant)>,
    pending_action: Option<PendingAction>,

    // Embedded in-app player (libmpv)
    parent_hwnd: Option<*mut std::ffi::c_void>,
    embedded: Option<embedded_player::EmbeddedPlayer>,
    playing_video: Option<Video>,
    player_prev_view: View,
    player_fullscreen: bool,
    seek_drag: Option<f64>,
}

impl YtLiteApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, String> {
        apply_theme(&cc.egui_ctx);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("Failed to start async runtime: {e}"))?;

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("Mozilla/5.0 (compatible; yt-lite/0.1)")
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

        let data_dir = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(APP_DIR_NAME);
        let log_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_DIR_NAME);
        let _ = fs::create_dir_all(&log_dir);

        let store = Arc::new(Store::load(data_dir).map_err(|e| format!("Store error: {e}"))?);
        let data = store.snapshot();
        let settings = data.settings.clone();

        let (tx, rx) = mpsc::channel();

        #[cfg(windows)]
        let parent_hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            cc.window_handle()
                .ok()
                .and_then(|h| match h.as_raw() {
                    RawWindowHandle::Win32(w) => Some(w.hwnd.get() as *mut std::ffi::c_void),
                    _ => None,
                })
        };
        #[cfg(not(windows))]
        let parent_hwnd: Option<*mut std::ffi::c_void> = None;

        let mut app = Self {
            rt,
            http,
            thumb_gate: Arc::new(Semaphore::new(6)),
            store,
            log_dir,
            data,
            tx,
            rx,
            view: View::Home,
            prev_view: View::Home,
            shown: PAGE,
            scroll_top: false,
            search_input: String::new(),
            focus_search: false,
            query: String::new(),
            results: Vec::new(),
            search_continuation: None,
            search_limit: SEARCH_STEP,
            search_sort: SearchSort::Relevance,
            hide_shorts: false,
            searching: false,
            search_error: String::new(),
            search_seq: 0,
            channel_id: String::new(),
            channel_title: String::new(),
            channel_videos: Vec::new(),
            channel_limit: CHANNEL_STEP,
            channel_loading: false,
            channel_error: String::new(),
            channel_seq: 0,
            feed: None,
            feed_loading: false,
            feed_generation: 0,
            sub_input: String::new(),
            submitting_sub: false,
            settings_max_res: settings.max_res,
            settings_cache_mb: settings.cache_mb,
            settings_sleep: settings.sleep_when_playing,
            settings_resume: settings.resume_playback,
            settings_renderer: settings.renderer,
            settings_cookies_source: settings.cookies_source,
            settings_cookies_file: settings.cookies_file,
            settings_flags: settings.extra_mpv_flags.join("\n"),
            settings_ytdlp: settings.ytdlp_path,
            settings_mpv: settings.mpv_path,
            health: None,
            health_checking: false,
            updating_ytdlp: false,
            update_output: String::new(),
            setup_modal_open: false,
            setup_prompted: false,
            installing_deps: false,
            install_failed: false,
            install_status: String::new(),
            install_progress: None,
            install_started: None,
            install_cancel: Arc::new(AtomicBool::new(false)),
            install_log: String::new(),
            thumbs: ThumbCache::new(),
            recently_launched: HashMap::new(),
            toast: None,
            pending_action: None,
            parent_hwnd,
            embedded: None,
            playing_video: None,
            player_prev_view: View::Home,
            player_fullscreen: false,
            seek_drag: None,
        };

        // Restore session if waking up from sleep-while-playing.
        let session_path = app.log_dir.join("session.json");
        if let Ok(bytes) = fs::read(&session_path) {
            let _ = fs::remove_file(&session_path);
            if let Ok(session) = serde_json::from_slice::<SavedSession>(&bytes) {
                app.view = if session.view == View::Player {
                    session.prev_view
                } else {
                    session.view
                };
                app.prev_view = session.prev_view;
                app.search_input = session.search_input;
                app.query = session.query;
                app.results = session.results;
                app.search_continuation = session.search_continuation;
                app.search_limit = session.search_limit.max(SEARCH_STEP);
                app.search_sort = session.search_sort;
                app.hide_shorts = session.hide_shorts;
                app.channel_id = session.channel_id;
                app.channel_title = session.channel_title;
                app.channel_videos = session.channel_videos;
                app.channel_limit = session.channel_limit.max(CHANNEL_STEP);
                app.shown = session.shown.max(PAGE);
            }
        }

        // Surface any playback error captured by the headless watcher.
        let err_path = app.log_dir.join("last_error.txt");
        if let Ok(msg) = fs::read_to_string(&err_path) {
            let _ = fs::remove_file(&err_path);
            if !msg.trim().is_empty() {
                app.show_toast(msg.trim().to_string(), 12000, &cc.egui_ctx);
            }
        }

        // Optional visual preview state for testing the setup dialog layout.
        if std::env::args().any(|a| a == "--preview-setup") {
            app.setup_modal_open = true;
            app.setup_prompted = true;
            app.installing_deps = true;
            app.install_started = Some(Instant::now() - Duration::from_secs(32));
            app.install_status =
                "Downloading https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe"
                    .into();
            app.install_progress = None;
            app.install_log = "Starting installation…\nUsing Windows Package Manager (winget)…\n\n=== [1/2] Installing yt-dlp (yt-dlp.yt-dlp)… ===\n".into();
            app.health = Some(Health {
                ytdlp: tools::ToolStatus { ok: false, detail: "missing".into() },
                deno: tools::ToolStatus { ok: true, detail: "Ready".into() },
                mpv: tools::ToolStatus { ok: false, detail: "missing".into() },
                ffmpeg: tools::ToolStatus { ok: false, detail: "missing".into() },
            });
        } else {
            app.check_health(cc.egui_ctx.clone());
        }
        if !app.data.subscriptions.is_empty() {
            app.load_feed(cc.egui_ctx.clone());
        }
        Ok(app)
    }

    fn save_session(&self) {
        let session = SavedSession {
            view: self.view,
            prev_view: self.prev_view,
            search_input: self.search_input.clone(),
            query: self.query.clone(),
            results: self.results.clone(),
            search_continuation: self.search_continuation.clone(),
            search_limit: self.search_limit,
            search_sort: self.search_sort,
            hide_shorts: self.hide_shorts,
            channel_id: self.channel_id.clone(),
            channel_title: self.channel_title.clone(),
            channel_videos: self.channel_videos.clone(),
            channel_limit: self.channel_limit,
            shown: self.shown,
        };
        if let Ok(json) = serde_json::to_vec(&session) {
            let _ = fs::create_dir_all(&self.log_dir);
            let _ = fs::write(self.log_dir.join("session.json"), json);
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>, ms: u64, ctx: &egui::Context) {
        let dur = Duration::from_millis(ms);
        self.toast = Some((msg.into(), Instant::now() + dur));
        ctx.request_repaint_after(dur);
    }

    fn switch_view(&mut self, next: View, ctx: &egui::Context) {
        if self.view == View::Player && next != View::Player {
            if let Some(p) = &mut self.embedded {
                p.stop();
            }
            if self.player_fullscreen {
                self.player_fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            self.seek_drag = None;
        }
        self.view = next;
        self.shown = PAGE;
        self.scroll_top = true;
        if next == View::Home && self.feed.is_none() && !self.feed_loading {
            self.load_feed(ctx.clone());
        }
    }

    fn open_channel(&mut self, channel_id: String, title: String, ctx: &egui::Context) {
        if !youtube::is_channel_id(&channel_id) {
            self.show_toast("Channel ID unavailable for this video", 4000, ctx);
            return;
        }
        if self.view != View::Channel {
            self.prev_view = self.view;
        }
        self.channel_id = channel_id;
        self.channel_title = title;
        self.channel_videos.clear();
        self.channel_error.clear();
        self.channel_limit = CHANNEL_STEP;
        self.switch_view(View::Channel, ctx);
        self.fetch_channel(ctx.clone());
    }

    fn fetch_channel(&mut self, ctx: egui::Context) {
        self.channel_seq += 1;
        let seq = self.channel_seq;
        self.channel_loading = true;
        let http = self.http.clone();
        let ytdlp_setting = self.data.settings.ytdlp_path.clone();
        let cid = self.channel_id.clone();
        let title = self.channel_title.clone();
        let limit = self.channel_limit;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ytdlp = tools::resolve("yt-dlp", &ytdlp_setting).ok();
            let result = youtube::fetch_channel_videos(&http, ytdlp, &cid, &title, limit).await;
            let _ = tx.send(Msg::Channel { seq, result });
            ctx.request_repaint();
        });
    }

    fn load_feed(&mut self, ctx: egui::Context) {
        self.feed_generation += 1;
        let generation = self.feed_generation;
        if self.data.subscriptions.is_empty() {
            self.feed = None;
            self.feed_loading = false;
            return;
        }
        self.feed_loading = true;
        let http = self.http.clone();
        let subs = self.data.subscriptions.clone();
        let ytdlp_setting = self.data.settings.ytdlp_path.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ytdlp = tools::resolve("yt-dlp", &ytdlp_setting).ok();
            let feed = youtube::feed(&http, ytdlp, subs).await;
            let _ = tx.send(Msg::Feed { generation, feed });
            ctx.request_repaint();
        });
    }

    fn start_search(&mut self, ctx: egui::Context) {
        let q = self.search_input.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.search_seq += 1;
        let seq = self.search_seq;
        self.query = q.clone();
        self.results.clear();
        self.search_continuation = None;
        self.search_error.clear();
        self.search_limit = SEARCH_STEP;
        self.searching = true;
        self.switch_view(View::Search, &ctx);

        let http = self.http.clone();
        let ytdlp_setting = self.data.settings.ytdlp_path.clone();
        let tx = self.tx.clone();
        let limit = self.search_limit;
        self.rt.spawn(async move {
            // Fast direct HTTP search (~0.4-1.4s); fall back to yt-dlp if it fails or returns empty.
            let (result, continuation) = match youtube::search_fast(&http, &q, None).await {
                Ok(page) if !page.videos.is_empty() => (Ok(page.videos), page.continuation),
                _ => match tools::resolve("yt-dlp", &ytdlp_setting) {
                    Ok(bin) => (youtube::search_n(&bin, &q, limit).await, None),
                    Err(e) => (Err(e), None),
                },
            };
            let _ = tx.send(Msg::Search {
                seq,
                limit,
                append: false,
                continuation,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn load_more_search(&mut self, ctx: egui::Context) {
        if self.searching || self.query.is_empty() {
            return;
        }
        self.search_seq += 1;
        let seq = self.search_seq;
        let next_limit = (self.search_limit + SEARCH_STEP).min(200);
        let q = self.query.clone();
        let cont = self.search_continuation.clone();
        self.searching = true;
        let http = self.http.clone();
        let ytdlp_setting = self.data.settings.ytdlp_path.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let (result, continuation) = if let Some(tok) = cont {
                match youtube::search_fast(&http, &q, Some(&tok)).await {
                    Ok(page) if !page.videos.is_empty() => (Ok(page.videos), page.continuation),
                    _ => match tools::resolve("yt-dlp", &ytdlp_setting) {
                        Ok(bin) => (youtube::search_n(&bin, &q, next_limit).await, None),
                        Err(e) => (Err(e), None),
                    },
                }
            } else {
                match tools::resolve("yt-dlp", &ytdlp_setting) {
                    Ok(bin) => (youtube::search_n(&bin, &q, next_limit).await, None),
                    Err(e) => (Err(e), None),
                }
            };
            let _ = tx.send(Msg::Search {
                seq,
                limit: next_limit,
                append: true,
                continuation,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn subscribe(&mut self, input: String, ctx: egui::Context) {
        let input = input.trim().to_string();
        if input.is_empty() || self.submitting_sub {
            return;
        }
        self.submitting_sub = true;
        let http = self.http.clone();
        let store = self.store.clone();
        let ytdlp_setting = self.data.settings.ytdlp_path.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res: Result<Subscription, String> = async {
                let ytdlp = || tools::resolve("yt-dlp", &ytdlp_setting);
                let sub = match youtube::parse_channel_input(&input)? {
                    youtube::ChannelInput::Url(url) => youtube::resolve_channel(&ytdlp()?, &url).await?,
                    youtube::ChannelInput::Id(id) => match youtube::fetch_rss(&http, &id).await {
                        Ok((title, _)) => Subscription { channel_id: id, title },
                        Err(_) => {
                            let url = format!("https://www.youtube.com/channel/{id}");
                            youtube::resolve_channel(&ytdlp()?, &url).await?
                        }
                    },
                };
                store.try_update(|d| {
                    if d.subscriptions.iter().any(|s| s.channel_id == sub.channel_id) {
                        return Err(format!("Already subscribed to {}", sub.title));
                    }
                    d.subscriptions.push(sub.clone());
                    d.subscriptions.sort_by_key(|s| s.title.to_lowercase());
                    Ok(())
                })?;
                Ok(sub)
            }
            .await;
            let _ = tx.send(Msg::Subscribed { result: res });
            ctx.request_repaint();
        });
    }

    fn import_csv(&mut self, ctx: &egui::Context) {
        let Some(path) = csv_io::pick_open_csv() else {
            return;
        };
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                self.show_toast(format!("Could not read file: {e}"), 8000, ctx);
                return;
            }
        };
        let parsed = csv_io::parse_subscriptions_csv(&text);
        if parsed.is_empty() {
            self.show_toast("No valid YouTube channel IDs found in that CSV.", 8000, ctx);
            return;
        }
        let res = self.store.update(|d| {
            let mut existing: HashSet<String> =
                d.subscriptions.iter().map(|s| s.channel_id.clone()).collect();
            let mut added = 0usize;
            let mut skipped = 0usize;
            for sub in parsed {
                if existing.insert(sub.channel_id.clone()) {
                    d.subscriptions.push(sub);
                    added += 1;
                } else {
                    skipped += 1;
                }
            }
            d.subscriptions.sort_by_key(|s| s.title.to_lowercase());
            (added, skipped)
        });
        match res {
            Ok((added, skipped)) => {
                self.data = self.store.snapshot();
                self.feed = None;
                self.feed_generation += 1;
                self.feed_loading = false;
                self.show_toast(
                    format!("Imported {added} channel(s) ({skipped} already subscribed)."),
                    6000,
                    ctx,
                );
            }
            Err(e) => self.show_toast(e, 8000, ctx),
        }
    }

    fn export_csv(&mut self, ctx: &egui::Context) {
        if self.data.subscriptions.is_empty() {
            self.show_toast("No subscriptions to export.", 4000, ctx);
            return;
        }
        let Some(path) = csv_io::pick_save_csv() else {
            return;
        };
        let csv = csv_io::export_subscriptions_csv(&self.data.subscriptions);
        match fs::write(&path, csv) {
            Ok(()) => self.show_toast(
                format!("Exported {} channel(s).", self.data.subscriptions.len()),
                5000,
                ctx,
            ),
            Err(e) => self.show_toast(format!("Could not save CSV: {e}"), 8000, ctx),
        }
    }

    fn check_health(&mut self, ctx: egui::Context) {
        self.health_checking = true;
        let ytdlp_path = self.data.settings.ytdlp_path.clone();
        let mpv_path = self.data.settings.mpv_path.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let has_embedded = embedded_player::find_libmpv().is_some();
            let (ytdlp, mpv_raw, deno, ffmpeg_raw) = futures::join!(
                tools::check("yt-dlp", &ytdlp_path),
                tools::check("mpv", &mpv_path),
                tools::check("deno", ""),
                tools::check("ffmpeg", ""),
            );
            let mpv = if let Some(dll) = embedded_player::find_libmpv() {
                tools::ToolStatus {
                    ok: true,
                    detail: format!("Embedded libmpv ({})", dll.display()),
                }
            } else {
                mpv_raw
            };
            let ffmpeg = if !ffmpeg_raw.ok && has_embedded {
                tools::ToolStatus {
                    ok: true,
                    detail: "Built into libmpv (standalone ffmpeg not needed)".into(),
                }
            } else {
                ffmpeg_raw
            };
            let _ = tx.send(Msg::Health(Health {
                ytdlp,
                mpv,
                deno,
                ffmpeg,
            }));
            ctx.request_repaint();
        });
    }

    fn missing_tools(&self) -> Vec<ToolKind> {
        let Some(h) = &self.health else { return Vec::new() };
        let mut missing = Vec::new();
        if !h.ytdlp.ok {
            missing.push(ToolKind::YtDlp);
        }
        if !h.deno.ok {
            missing.push(ToolKind::Deno);
        }
        if !h.mpv.ok {
            missing.push(ToolKind::Mpv);
        }
        missing
    }

    fn start_install(&mut self, kinds: Vec<ToolKind>, ctx: egui::Context) {
        if self.installing_deps || kinds.is_empty() {
            return;
        }
        self.installing_deps = true;
        self.install_failed = false;
        self.install_status = "Starting winget installer…".into();
        self.install_progress = None;
        self.install_started = Some(Instant::now());
        self.install_cancel = Arc::new(AtomicBool::new(false));
        self.install_log = "Starting installation…\n".into();
        let cancel = self.install_cancel.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ev_tx = tx.clone();
            let ev_ctx = ctx.clone();
            let out = setup::install_tools(kinds, cancel, move |ev| {
                let _ = ev_tx.send(Msg::InstallEvent(ev));
                ev_ctx.request_repaint();
            })
            .await;
            let _ = tx.send(Msg::InstallDone {
                success: out.success,
                cancelled: out.cancelled,
            });
            ctx.request_repaint();
        });
    }

    fn start_direct_download(&mut self, kinds: Vec<ToolKind>, ctx: egui::Context) {
        if self.installing_deps || kinds.is_empty() {
            return;
        }
        self.installing_deps = true;
        self.install_failed = false;
        self.install_status = "Connecting to GitHub releases…".into();
        self.install_progress = Some(0.0);
        self.install_started = Some(Instant::now());
        self.install_cancel = Arc::new(AtomicBool::new(false));
        self.install_log = "Starting direct download from GitHub releases…\n".into();
        let http = self.http.clone();
        let cancel = self.install_cancel.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ev_tx = tx.clone();
            let ev_ctx = ctx.clone();
            let out = setup::direct_download_tools(&http, kinds, cancel, move |ev| {
                let _ = ev_tx.send(Msg::InstallEvent(ev));
                ev_ctx.request_repaint();
            })
            .await;
            let _ = tx.send(Msg::InstallDone {
                success: out.success,
                cancelled: out.cancelled,
            });
            ctx.request_repaint();
        });
    }

    fn cancel_install(&mut self) {
        self.install_cancel.store(true, Ordering::Relaxed);
        self.install_status = "Cancelling…".into();
    }

    fn render_install_progress(&mut self, ui: &mut egui::Ui, log_salt: &str, max_h: f32) {
        if self.installing_deps {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            let elapsed = self
                .install_started
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0);
            let mins = elapsed / 60;
            let secs = elapsed % 60;
            let right_meta = match self.install_progress {
                Some(frac) => format!("{:.0}%  ·  {mins}:{secs:02}", frac * 100.0),
                None => format!("{mins}:{secs:02}"),
            };
            let status_text = shorten_status(if self.install_status.is_empty() {
                "Working…"
            } else {
                &self.install_status
            });

            ui.add_space(10.0);
            // Reserve space on the right FIRST so status text can never collide with the timer.
            let full_w = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(full_w, 20.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(right_meta)
                            .color(MUTED)
                            .monospace()
                            .size(12.0),
                    );
                    ui.add_space(12.0);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.spinner();
                        ui.add(
                            egui::Label::new(
                                RichText::new(status_text).color(TEXT).size(12.5),
                            )
                            .truncate(),
                        );
                    });
                },
            );

            ui.add_space(6.0);
            // Sleek custom 6px progress bar (avoids egui's cramped 0%-pill + overlapping text).
            let bar_w = ui.available_width().max(80.0);
            let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 6.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(
                bar_rect,
                CornerRadius::same(3),
                Color32::from_rgb(0x2c, 0x2c, 0x2c),
            );
            match self.install_progress {
                Some(frac) => {
                    let f = frac.clamp(0.0, 1.0);
                    if f > 0.0 {
                        let fill_rect = egui::Rect::from_min_size(
                            bar_rect.min,
                            Vec2::new(bar_rect.width() * f, bar_rect.height()),
                        );
                        painter.rect_filled(fill_rect, CornerRadius::same(3), ACCENT);
                    }
                }
                None => {
                    let t = ui.input(|i| i.time) as f32;
                    let seg_w = bar_rect.width() * 0.28;
                    let travel = (bar_rect.width() - seg_w).max(0.0);
                    // Smooth ping-pong slide
                    let phase = (t * 0.9).sin() * 0.5 + 0.5;
                    let x0 = bar_rect.min.x + travel * phase;
                    let seg_rect = egui::Rect::from_min_size(
                        egui::pos2(x0, bar_rect.min.y),
                        Vec2::new(seg_w, bar_rect.height()),
                    );
                    painter.rect_filled(seg_rect, CornerRadius::same(3), ACCENT);
                }
            }
        }

        if !self.install_log.is_empty() {
            ui.add_space(10.0);
            Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt(log_salt)
                        .max_height(max_h)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.install_log.trim_end())
                                        .monospace()
                                        .color(Color32::from_rgb(0xd8, 0xd8, 0xd8))
                                        .size(11.5),
                                )
                                .wrap(),
                            );
                        });
                });
        }
    }

    fn update_ytdlp(&mut self, ctx: egui::Context) {
        if self.updating_ytdlp {
            return;
        }
        self.updating_ytdlp = true;
        self.update_output = "Running yt-dlp -U …".into();
        let ytdlp_path = self.data.settings.ytdlp_path.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = match tools::resolve("yt-dlp", &ytdlp_path) {
                Ok(bin) => match tools::run(&bin, &["-U"], 180).await {
                    Ok(out) => (
                        out.success,
                        format!("{}{}", out.stdout, out.stderr).trim().to_string(),
                    ),
                    Err(e) => (false, e),
                },
                Err(e) => (false, e),
            };
            let _ = tx.send(Msg::UpdateYtdlp {
                success: res.0,
                output: res.1,
            });
            ctx.request_repaint();
        });
    }

    fn play_external(&mut self, mut video: Video, audio_only: bool, ctx: &egui::Context) {
        if !youtube::is_video_id(&video.id) {
            self.show_toast("Invalid video ID", 6000, ctx);
            return;
        }
        video.thumbnail = youtube::thumbnail(&video.id);

        let now = Instant::now();
        self.recently_launched.retain(|_, t| now.duration_since(*t) < Duration::from_secs(2));
        let key = (video.id.clone(), audio_only);
        if self.recently_launched.contains_key(&key) {
            return;
        }
        self.recently_launched.insert(key, now);

        let sleep = self.data.settings.sleep_when_playing;
        self.show_toast(
            if sleep {
                "Opening mpv (sleeping to free RAM)…"
            } else if audio_only {
                "Starting audio…"
            } else {
                "Opening mpv…"
            },
            4000,
            ctx,
        );

        let settings = self.data.settings.clone();
        let log_dir = self.log_dir.clone();
        let store = self.store.clone();
        let tx = self.tx.clone();
        let ctx_bg = ctx.clone();

        if sleep {
            self.save_session();
            self.rt.spawn_blocking(move || {
                let res = player::launch_detached(
                    &settings,
                    &log_dir,
                    &video.id,
                    audio_only,
                    video.is_live,
                )
                    .and_then(|launched| {
                        let _ = store.update(|d| d.record_watch(video.clone(), unix_now()));
                        player::spawn_watcher(&launched, &log_dir, &video.title)?;
                        Ok(())
                    });
                match res {
                    Ok(()) => {
                        let _ = tx.send(Msg::SleepNow);
                    }
                    Err(e) => {
                        let _ = fs::remove_file(log_dir.join("session.json"));
                        let _ = tx.send(Msg::Toast(e, 8000));
                    }
                }
                ctx_bg.request_repaint();
            });
            return;
        }

        self.rt.spawn_blocking(move || {
            let fail_tx = tx.clone();
            let fail_ctx = ctx_bg.clone();
            let launch_res = player::launch(
                &settings,
                log_dir,
                &video.id,
                video.title.clone(),
                audio_only,
                video.is_live,
                move |title, message| {
                    let reason: Vec<&str> = message.lines().collect();
                    let start = reason.len().saturating_sub(3);
                    let tail = reason[start..].join(" ");
                    let _ = fail_tx.send(Msg::Toast(
                        format!("Could not play “{title}”. Try updating yt-dlp. {tail}"),
                        12000,
                    ));
                    fail_ctx.request_repaint();
                },
            );
            let result = launch_res.and_then(|_| {
                store.update(|d| d.record_watch(video.clone(), unix_now()))?;
                Ok(video)
            });
            let _ = tx.send(Msg::PlayResult { result });
            ctx_bg.request_repaint();
        });
    }

    fn play(&mut self, mut video: Video, audio_only: bool, ctx: &egui::Context) {
        if !youtube::is_video_id(&video.id) {
            self.show_toast("Invalid video ID", 6000, ctx);
            return;
        }
        video.thumbnail = youtube::thumbnail(&video.id);

        // Prefer the built-in in-app libmpv player when libmpv-2.dll is present.
        if embedded_player::find_libmpv().is_some() {
            if let Some(parent_hwnd) = self.parent_hwnd {
                if self.embedded.is_none() {
                    let wl = self.log_dir.join("watch_later");
                    match embedded_player::EmbeddedPlayer::new(
                        parent_hwnd,
                        &self.data.settings,
                        &wl,
                    ) {
                        Ok(p) => self.embedded = Some(p),
                        Err(e) => {
                            self.show_toast(format!("Embedded player unavailable: {e}"), 6000, ctx);
                            self.play_external(video, audio_only, ctx);
                            return;
                        }
                    }
                }
                if self.view != View::Player {
                    self.player_prev_view = self.view;
                }
                let settings = self.data.settings.clone();
                if let Some(p) = &mut self.embedded {
                    p.load_video(&settings, &video.id, audio_only, video.is_live);
                }
                self.playing_video = Some(video.clone());
                self.seek_drag = None;
                self.view = View::Player;
                let _ = self.store.update(|d| d.record_watch(video, unix_now()));
                self.data = self.store.snapshot();
                return;
            }
        }
        self.play_external(video, audio_only, ctx);
    }

    fn toggle_player_fullscreen(&mut self, ctx: &egui::Context) {
        self.player_fullscreen = !self.player_fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.player_fullscreen));
    }

    fn render_player_view(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if let Some(p) = &mut self.embedded {
            p.poll_events();
        }
        let state = self
            .embedded
            .as_ref()
            .map(|p| p.state.clone())
            .unwrap_or_default();
        if state.active || state.loading {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        // Player keyboard shortcuts
        if !ctx.egui_wants_keyboard_input() && !self.setup_modal_open {
            let (space, left, right, up, down, mute, full, esc) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.key_pressed(egui::Key::ArrowUp),
                    i.key_pressed(egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::M),
                    i.key_pressed(egui::Key::F),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if let Some(p) = &mut self.embedded {
                if space { p.toggle_pause(); }
                if left { p.seek_relative(-10.0); }
                if right { p.seek_relative(10.0); }
                if up { p.set_volume(state.volume + 5.0); }
                if down { p.set_volume(state.volume - 5.0); }
                if mute { p.toggle_mute(); }
            }
            if full {
                self.toggle_player_fullscreen(&ctx);
            }
            if esc {
                if self.player_fullscreen {
                    self.toggle_player_fullscreen(&ctx);
                } else {
                    let back = self.player_prev_view;
                    self.switch_view(back, &ctx);
                    return;
                }
            }
        }

        let Some(video) = self.playing_video.clone() else {
            let back = self.player_prev_view;
            self.switch_view(back, &ctx);
            return;
        };

        // Top player bar (Back, title, channel, LIVE badge, Pop out)
        let mut go_back = false;
        let mut open_ext = false;
        let mut open_chan = false;
        if !self.player_fullscreen {
            Frame::new()
                .fill(Color32::from_rgb(0x14, 0x14, 0x14))
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if ui.add(styled_button("← Back")).clicked() {
                            go_back = true;
                        }
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&video.title).color(TEXT).strong().size(14.5),
                                )
                                .truncate(),
                            );
                            ui.horizontal(|ui| {
                                let ch = ui.add(
                                    egui::Label::new(
                                        RichText::new(&video.channel).color(MUTED).size(12.0),
                                    )
                                    .sense(Sense::click()),
                                );
                                if ch.hovered() && video.channel_id.is_some() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if ch.clicked() && video.channel_id.is_some() {
                                    open_chan = true;
                                }
                                if state.is_live {
                                    ui.label(
                                        RichText::new("  ● LIVE").color(ACCENT).strong().size(11.5),
                                    );
                                }
                            });
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add(styled_button("Pop out")).clicked() {
                                open_ext = true;
                            }
                        });
                    });
                });
        }

        if go_back {
            let back = self.player_prev_view;
            self.switch_view(back, &ctx);
            return;
        }
        if open_chan {
            if let Some(cid) = video.channel_id.clone() {
                let title = video.channel.clone();
                self.open_channel(cid, title, &ctx);
                return;
            }
        }
        if open_ext {
            if let Some(p) = &mut self.embedded {
                p.stop();
            }
            let back = self.player_prev_view;
            self.switch_view(back, &ctx);
            self.play_external(video, state.audio_only, &ctx);
            return;
        }

        // Video viewport area (reserves 78px at the bottom for custom controls bar).
        let controls_h = 78.0;
        let video_h = (ui.available_height() - controls_h).max(120.0);
        let (video_rect, video_resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), video_h),
            Sense::click(),
        );
        ui.painter()
            .rect_filled(video_rect, CornerRadius::ZERO, Color32::BLACK);

        if video_resp.double_clicked() {
            self.toggle_player_fullscreen(&ctx);
        } else if video_resp.clicked() && !state.loading && state.error.is_none() {
            if let Some(p) = &self.embedded {
                p.toggle_pause();
            }
        }

        let show_native_surface =
            !self.setup_modal_open && !state.audio_only && !state.loading && state.error.is_none();

        if let Some(p) = &mut self.embedded {
            if show_native_surface {
                let ppp = ctx.pixels_per_point();
                let x = (video_rect.min.x * ppp).round() as i32;
                let y = (video_rect.min.y * ppp).round() as i32;
                let w = (video_rect.width() * ppp).round() as i32;
                let h = (video_rect.height() * ppp).round() as i32;
                p.set_rect(x, y, w, h);
            } else {
                p.set_visible(false);
            }
        }

        // Draw loading / audio-only / error / ended overlay inside the dark video frame.
        if !show_native_surface {
            let center = video_rect.center();
            if let Some(err) = &state.error {
                let err_rect = video_rect.shrink2(Vec2::new(40.0, 40.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(err_rect), |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space((err_rect.height() * 0.35).max(0.0));
                        ui.label(
                            RichText::new("Could not play video")
                                .color(ACCENT)
                                .strong()
                                .size(16.0),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(err).color(TEXT).monospace().size(12.0),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Try updating yt-dlp in Settings or clicking Pop out.")
                                .color(MUTED)
                                .size(12.5),
                        );
                    });
                });
            } else if state.loading {
                ui.painter().text(
                    center,
                    Align2::CENTER_CENTER,
                    "Loading stream…",
                    FontId::proportional(15.0),
                    TEXT,
                );
            } else if state.audio_only {
                ui.painter().text(
                    center - Vec2::new(0.0, 10.0),
                    Align2::CENTER_CENTER,
                    "Audio only mode",
                    FontId::proportional(16.0),
                    TEXT,
                );
                ui.painter().text(
                    center + Vec2::new(0.0, 14.0),
                    Align2::CENTER_CENTER,
                    &video.title,
                    FontId::proportional(13.0),
                    MUTED,
                );
            } else if state.ended {
                ui.painter().text(
                    center,
                    Align2::CENTER_CENTER,
                    "Playback finished — press Space or click Back",
                    FontId::proportional(14.0),
                    MUTED,
                );
            }
        }

        // Bottom controls bar
        Frame::new()
            .fill(Color32::from_rgb(0x14, 0x14, 0x14))
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Seek bar (or live indicator)
                if state.is_live {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("● LIVE STREAM")
                                .color(ACCENT)
                                .strong()
                                .size(12.0),
                        );
                        if state.cached_time > 0.0 {
                            ui.label(
                                RichText::new(format!("· Buffer {:.0}s", state.cached_time))
                                    .color(MUTED)
                                    .size(12.0),
                            );
                        }
                    });
                } else {
                    let total = state.duration.max(0.0);
                    let display_pos = self.seek_drag.unwrap_or(state.time_pos).clamp(0.0, total);
                    let bar_w = ui.available_width().max(100.0);
                    let (seek_rect, seek_resp) = ui.allocate_exact_size(
                        Vec2::new(bar_w, 16.0),
                        Sense::click_and_drag(),
                    );
                    let cy = seek_rect.center().y;
                    let track_rect = egui::Rect::from_min_max(
                        egui::pos2(seek_rect.min.x, cy - 2.5),
                        egui::pos2(seek_rect.max.x, cy + 2.5),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(track_rect, CornerRadius::same(3), Color32::from_rgb(0x3a, 0x3a, 0x3a));

                    if total > 0.0 {
                        let cached_frac = ((state.time_pos + state.cached_time) / total).clamp(0.0, 1.0) as f32;
                        let buf_rect = egui::Rect::from_min_max(
                            track_rect.min,
                            egui::pos2(track_rect.min.x + track_rect.width() * cached_frac, track_rect.max.y),
                        );
                        painter.rect_filled(buf_rect, CornerRadius::same(3), Color32::from_rgb(0x66, 0x66, 0x66));

                        let played_frac = (display_pos / total).clamp(0.0, 1.0) as f32;
                        let played_x = track_rect.min.x + track_rect.width() * played_frac;
                        let fill_rect = egui::Rect::from_min_max(
                            track_rect.min,
                            egui::pos2(played_x, track_rect.max.y),
                        );
                        painter.rect_filled(fill_rect, CornerRadius::same(3), ACCENT);

                        let knob_r = if seek_resp.hovered() || seek_resp.dragged() { 7.0 } else { 5.0 };
                        painter.circle_filled(egui::pos2(played_x, cy), knob_r, ACCENT);
                    }

                    if seek_resp.hovered() || seek_resp.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if total > 0.0 && (seek_resp.dragged() || seek_resp.clicked()) {
                        if let Some(pos) = seek_resp.interact_pointer_pos() {
                            let frac = ((pos.x - track_rect.min.x) / track_rect.width()).clamp(0.0, 1.0) as f64;
                            let target = frac * total;
                            if seek_resp.dragged() {
                                self.seek_drag = Some(target);
                            } else {
                                self.seek_drag = None;
                                if let Some(p) = &self.embedded {
                                    p.seek_absolute(target);
                                }
                            }
                        }
                    }
                    if seek_resp.drag_stopped() {
                        if let Some(target) = self.seek_drag.take() {
                            if let Some(p) = &self.embedded {
                                p.seek_absolute(target);
                            }
                        }
                    }
                }

                ui.add_space(6.0);

                // Transport & audio controls row
                ui.horizontal(|ui| {
                    // Play / Pause with crisp painted icon
                    let (pp_rect, pp_resp) =
                        ui.allocate_exact_size(Vec2::new(36.0, 32.0), Sense::click());
                    let pp_fill = if pp_resp.is_pointer_button_down_on() {
                        Color32::from_rgb(0x4c, 0x4c, 0x4c)
                    } else if pp_resp.hovered() {
                        Color32::from_rgb(0x36, 0x36, 0x36)
                    } else {
                        Color32::from_rgb(0x24, 0x24, 0x24)
                    };
                    ui.painter().rect_filled(pp_rect, CornerRadius::same(8), pp_fill);
                    let c = pp_rect.center();
                    if state.paused {
                        ui.painter().add(Shape::convex_polygon(
                            vec![
                                egui::pos2(c.x - 4.5, c.y - 6.5),
                                egui::pos2(c.x + 6.5, c.y),
                                egui::pos2(c.x - 4.5, c.y + 6.5),
                            ],
                            Color32::WHITE,
                            Stroke::NONE,
                        ));
                    } else {
                        ui.painter().rect_filled(
                            egui::Rect::from_center_size(egui::pos2(c.x - 3.5, c.y), Vec2::new(3.5, 12.0)),
                            CornerRadius::same(1),
                            Color32::WHITE,
                        );
                        ui.painter().rect_filled(
                            egui::Rect::from_center_size(egui::pos2(c.x + 3.5, c.y), Vec2::new(3.5, 12.0)),
                            CornerRadius::same(1),
                            Color32::WHITE,
                        );
                    }
                    if pp_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if pp_resp.clicked() {
                        if let Some(p) = &self.embedded {
                            p.toggle_pause();
                        }
                    }

                    if !state.is_live {
                        if ui.add(styled_button("-10s")).clicked() {
                            if let Some(p) = &self.embedded { p.seek_relative(-10.0); }
                        }
                        if ui.add(styled_button("+10s")).clicked() {
                            if let Some(p) = &self.embedded { p.seek_relative(10.0); }
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_duration(self.seek_drag.unwrap_or(state.time_pos)),
                                format_duration(state.duration)
                            ))
                            .color(TEXT)
                            .monospace()
                            .size(12.5),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let fs_label = if self.player_fullscreen {
                            "Exit Fullscreen"
                        } else {
                            "Fullscreen"
                        };
                        if ui.add(styled_button(fs_label)).clicked() {
                            self.toggle_player_fullscreen(&ctx);
                        }

                        let mut speed = state.speed;
                        egui::ComboBox::from_id_salt("player_speed")
                            .width(64.0)
                            .selected_text(format!("{speed:.2}").trim_end_matches('0').trim_end_matches('.').to_string() + "x")
                            .show_ui(ui, |ui| {
                                for s in [0.5, 0.75, 1.0, 1.25, 1.5, 2.0] {
                                    if ui.selectable_value(&mut speed, s, format!("{s}x")).changed() {
                                        if let Some(p) = &self.embedded {
                                            p.set_speed(s);
                                        }
                                    }
                                }
                            });

                        let mut vol = state.volume;
                        if ui
                            .add(
                                egui::Slider::new(&mut vol, 0.0..=100.0)
                                    .show_value(false)
                                    .trailing_fill(true),
                            )
                            .changed()
                        {
                            if let Some(p) = &self.embedded {
                                p.set_volume(vol);
                            }
                        }

                        let mute_label = if state.muted || state.volume <= 0.5 {
                            "Unmute"
                        } else {
                            "Mute"
                        };
                        if ui.add(styled_button(mute_label)).clicked() {
                            if let Some(p) = &self.embedded {
                                p.toggle_mute();
                            }
                        }
                    });
                });
            });
    }

    fn request_thumb(&mut self, video: &Video, ctx: &egui::Context) {
        if self.thumbs.textures.contains_key(&video.id)
            || self.thumbs.inflight.contains(&video.id)
            || self.thumbs.failed.contains(&video.id)
        {
            return;
        }
        let id = video.id.clone();
        let url = youtube::thumbnail(&id);
        self.thumbs.inflight.insert(id.clone());

        let http = self.http.clone();
        let gate = self.thumb_gate.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _permit = match gate.acquire().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let bytes = match http.get(url).send().await {
                Ok(r) if r.status().is_success() => r.bytes().await.ok(),
                _ => None,
            };
            let image = match bytes {
                Some(b) => tokio::task::spawn_blocking(move || decode_thumbnail(&b))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let _ = tx.send(Msg::Thumb { id, image });
            ctx.request_repaint();
        });
    }

    fn drain_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Feed { generation, feed } => {
                    if generation == self.feed_generation {
                        self.feed = Some(feed);
                        self.feed_loading = false;
                    }
                }
                Msg::Search {
                    seq,
                    limit,
                    append,
                    continuation,
                    result,
                } => {
                    if seq == self.search_seq {
                        self.searching = false;
                        match result {
                            Ok(v) => {
                                self.search_limit = limit;
                                self.search_continuation = continuation;
                                if append {
                                    let mut seen: HashSet<String> =
                                        self.results.iter().map(|x| x.id.clone()).collect();
                                    for item in v {
                                        if seen.insert(item.id.clone()) {
                                            self.results.push(item);
                                        }
                                    }
                                } else {
                                    self.results = v;
                                }
                                self.search_error.clear();
                            }
                            Err(e) => self.search_error = e,
                        }
                    }
                }
                Msg::Channel { seq, result } => {
                    if seq == self.channel_seq {
                        self.channel_loading = false;
                        match result {
                            Ok((title, videos)) => {
                                if !title.is_empty() {
                                    self.channel_title = title;
                                }
                                self.channel_videos = videos;
                                self.channel_error.clear();
                            }
                            Err(e) => self.channel_error = e,
                        }
                    }
                }
                Msg::Subscribed { result } => {
                    self.submitting_sub = false;
                    match result {
                        Ok(sub) => {
                            self.data = self.store.snapshot();
                            self.feed = None;
                            self.feed_generation += 1;
                            self.feed_loading = false;
                            self.sub_input.clear();
                            self.show_toast(format!("Subscribed to {}", sub.title), 4000, ctx);
                            if self.view == View::Home {
                                self.load_feed(ctx.clone());
                            }
                        }
                        Err(e) => self.show_toast(e, 8000, ctx),
                    }
                }
                Msg::Health(h) => {
                    let missing = !h.ytdlp.ok || !h.mpv.ok || !h.deno.ok;
                    self.health = Some(h);
                    self.health_checking = false;
                    if missing && !self.setup_prompted {
                        self.setup_modal_open = true;
                        self.setup_prompted = true;
                    } else if !missing && self.setup_modal_open && !self.installing_deps {
                        self.setup_modal_open = false;
                        self.install_failed = false;
                        self.show_toast("All dependencies are installed and ready!", 4000, ctx);
                    }
                }
                Msg::InstallEvent(ev) => match ev {
                    InstallEvent::Status(s) => self.install_status = s,
                    InstallEvent::Line(line) => {
                        if !self.install_log.is_empty() && !self.install_log.ends_with('\n') {
                            self.install_log.push('\n');
                        }
                        self.install_log.push_str(&line);
                        self.install_log.push('\n');
                    }
                    InstallEvent::Progress(p) => self.install_progress = p,
                },
                Msg::InstallDone { success, cancelled } => {
                    self.installing_deps = false;
                    self.install_progress = None;
                    self.install_started = None;
                    self.install_status.clear();
                    self.install_failed = !success && !cancelled;
                    if cancelled {
                        self.show_toast("Installation cancelled.", 4000, ctx);
                    } else if success {
                        self.show_toast("Installation finished — verifying tools…", 4000, ctx);
                    } else {
                        self.show_toast(
                            "Some tools failed to install. Try Direct Download or check the log.",
                            8000,
                            ctx,
                        );
                    }
                    self.check_health(ctx.clone());
                }
                Msg::UpdateYtdlp { success, output } => {
                    self.updating_ytdlp = false;
                    let mut text = if output.is_empty() {
                        if success { "Done." } else { "Update failed." }.to_string()
                    } else {
                        output
                    };
                    if !success {
                        text.push_str("\n\nIf yt-dlp came from pip, pipx, brew, winget or apt, update it with that tool instead.");
                    }
                    self.update_output = text;
                    self.check_health(ctx.clone());
                }
                Msg::Thumb { id, image } => {
                    self.thumbs.insert(ctx, id, image);
                }
                Msg::PlayResult { result } => match result {
                    Ok(_) => self.data = self.store.snapshot(),
                    Err(e) => self.show_toast(e, 8000, ctx),
                },
                Msg::SleepNow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Msg::Toast(text, ms) => {
                    self.show_toast(text, ms, ctx);
                }
            }
        }

        if let Some((_, expires)) = &self.toast {
            if Instant::now() >= *expires {
                self.toast = None;
            }
        }
    }

    fn run_pending_action(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending_action.take() else { return };
        match action {
            PendingAction::Play(video, audio_only) => self.play(video, audio_only, ctx),
            PendingAction::OpenChannel(id, title) => self.open_channel(id, title, ctx),
            PendingAction::CopyUrl(id) => {
                ctx.copy_text(youtube::watch_url(&id));
                self.show_toast("URL copied", 3000, ctx);
            }
            PendingAction::ToggleBookmark(mut video) => {
                if !youtube::is_video_id(&video.id) {
                    self.show_toast("Invalid video ID", 6000, ctx);
                    return;
                }
                video.thumbnail = youtube::thumbnail(&video.id);
                let res = self.store.update(|d| {
                    let before = d.bookmarks.len();
                    d.bookmarks.retain(|b| b.id != video.id);
                    let added = before == d.bookmarks.len();
                    if added {
                        d.bookmarks.insert(0, video);
                    }
                    added
                });
                match res {
                    Ok(added) => {
                        self.data = self.store.snapshot();
                        self.show_toast(
                            if added { "Bookmarked" } else { "Bookmark removed" },
                            3000,
                            ctx,
                        );
                    }
                    Err(e) => self.show_toast(e, 8000, ctx),
                }
            }
            PendingAction::Subscribe(channel_id) => self.subscribe(channel_id, ctx.clone()),
            PendingAction::RemoveHistory(id) => {
                if let Err(e) = self.store.update(|d| d.history.retain(|h| h.video.id != id)) {
                    self.show_toast(e, 8000, ctx);
                } else {
                    self.data = self.store.snapshot();
                }
            }
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("header")
            .exact_size(56.0)
            .frame(Frame::new().fill(BG).inner_margin(Margin::symmetric(16, 8)))
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.set_width(ui.available_width());
                    // Logo with crisp painted red play triangle
                    ui.allocate_ui(Vec2::new(148.0, 32.0), |ui| {
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (tri_rect, _) =
                                ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::hover());
                            let c = tri_rect.center();
                            ui.painter().add(Shape::convex_polygon(
                                vec![
                                    egui::pos2(c.x - 5.0, c.y - 6.0),
                                    egui::pos2(c.x + 6.0, c.y),
                                    egui::pos2(c.x - 5.0, c.y + 6.0),
                                ],
                                ACCENT,
                                Stroke::NONE,
                            ));
                            ui.label(RichText::new("YT Lite").color(TEXT).size(17.0).strong());
                        });
                    });

                    // Centered search bar
                    let avail = ui.available_width();
                    let bar_w = (avail - 20.0).clamp(180.0, 600.0);
                    let side_pad = ((avail - bar_w) * 0.5).max(0.0);
                    ui.add_space(side_pad);

                    let input_w = (bar_w - 86.0).max(100.0);
                    let edit = egui::TextEdit::singleline(&mut self.search_input)
                        .hint_text("Search YouTube  ( / )")
                        .desired_width(input_w)
                        .margin(Margin::symmetric(14, 7));
                    let resp = ui.add(edit);
                    if self.focus_search {
                        resp.request_focus();
                        self.focus_search = false;
                    }
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let search_btn = ui.add(
                        egui::Button::new(RichText::new("Search").color(TEXT).size(13.5))
                            .corner_radius(CornerRadius::same(16))
                            .min_size(Vec2::new(76.0, 32.0)),
                    );
                    if search_btn.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let clicked = search_btn.clicked();
                    if enter || clicked {
                        self.start_search(ctx);
                    }
                });
            });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::left("sidebar")
            .exact_size(180.0)
            .resizable(false)
            .frame(Frame::new().fill(BG).inner_margin(Margin::same(8)))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (target, label) in [
                    (View::Home, "Home"),
                    (View::History, "History"),
                    (View::Bookmarks, "Bookmarks"),
                    (View::Subscriptions, "Subscriptions"),
                    (View::Settings, "Settings"),
                ] {
                    let active = self.view == target;
                    let resp = ui
                        .with_layout(Layout::top_down_justified(Align::Min), |ui| {
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 34.0),
                                Sense::click(),
                            );
                            let fill = if resp.is_pointer_button_down_on() {
                                Color32::from_rgb(0x3a, 0x3a, 0x3a)
                            } else if resp.hovered() {
                                Color32::from_rgb(0x28, 0x28, 0x28)
                            } else if active {
                                HOVER
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter()
                                .rect_filled(rect, CornerRadius::same(8), fill);
                            let text_color = if active || resp.hovered() { TEXT } else { Color32::from_rgb(0xd8, 0xd8, 0xd8) };
                            let galley = ui.painter().layout_no_wrap(
                                label.to_string(),
                                FontId::proportional(14.0),
                                text_color,
                            );
                            let pos = egui::pos2(rect.min.x + 14.0, rect.center().y - galley.size().y * 0.5);
                            ui.painter().galley(pos, galley, text_color);
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            resp
                        })
                        .inner;
                    if resp.clicked() {
                        self.switch_view(target, &ctx);
                    }
                }
            });
    }

    fn render_setup_banner(&mut self, ui: &mut egui::Ui) {
        let missing = self.missing_tools();
        if missing.is_empty() {
            return;
        }
        let ctx = ui.ctx().clone();
        Frame::new()
            .fill(WARN_BG)
            .stroke(Stroke::new(1.0, WARN_BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Setup needed").color(TEXT).strong());
                        let names: Vec<&str> = missing.iter().map(|k| k.display_name()).collect();
                        ui.label(
                            RichText::new(format!("Missing: {}", names.join(", ")))
                                .color(TEXT)
                                .size(13.0),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(styled_button("Open setup")).clicked() {
                            self.setup_modal_open = true;
                        }
                        if setup::has_installer()
                            && ui
                                .add_enabled(
                                    !self.installing_deps,
                                    accent_button("Install missing"),
                                )
                                .clicked()
                        {
                            self.setup_modal_open = true;
                            self.start_install(missing.clone(), ctx);
                        }
                    });
                });
            });
        ui.add_space(12.0);
    }

    fn render_setup_modal(&mut self, ctx: &egui::Context) {
        if !self.setup_modal_open {
            return;
        }
        let missing = self.missing_tools();
        let has_installer = setup::has_installer();
        let show_direct_fallback = cfg!(windows) && (!has_installer || self.install_failed);
        let screen = ctx.content_rect();
        let modal_w = (screen.width() - 48.0).clamp(360.0, 580.0);

        // Opaque dark scrim so background text doesn't visually clutter the dialog.
        egui::Area::new(Id::unique("setup_backdrop"))
            .fixed_pos(screen.min)
            .order(egui::Order::Middle)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(195));
            });

        egui::Area::new(Id::unique("setup_modal_card"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(0x18, 0x18, 0x18))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(0x3a, 0x3a, 0x3a)))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(22))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 32,
                        spread: 0,
                        color: Color32::from_black_alpha(180),
                    })
                    .show(ui, |ui| {
                        ui.set_width(modal_w - 44.0);
                        ui.spacing_mut().item_spacing.y = 4.0;

                        ui.label(
                            RichText::new("First-time setup")
                                .color(TEXT)
                                .size(19.0)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(
                                "YT Lite needs these lightweight companion tools to search YouTube and play videos.",
                            )
                            .color(Color32::from_rgb(0xb8, 0xb8, 0xb8))
                            .size(13.0),
                        );
                        ui.add_space(12.0);

                        let mut install_one: Option<ToolKind> = None;
                        let installing = self.installing_deps;
                        let active_name = self.install_status.to_ascii_lowercase();
                        if let Some(h) = &self.health {
                            for (kind, st) in [
                                (ToolKind::YtDlp, &h.ytdlp),
                                (ToolKind::Deno, &h.deno),
                                (ToolKind::Mpv, &h.mpv),
                            ] {
                                Frame::new()
                                    .fill(Color32::from_rgb(0x10, 0x10, 0x10))
                                    .stroke(Stroke::new(1.0, BORDER))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(14, 10))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            let (color, mark) = if st.ok {
                                                (GREEN, "✓")
                                            } else {
                                                (ACCENT, "✗")
                                            };
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{mark} {}",
                                                        kind.display_name()
                                                    ))
                                                    .color(color)
                                                    .size(14.0)
                                                    .strong(),
                                                );
                                                ui.label(
                                                    RichText::new(kind.purpose())
                                                        .color(Color32::from_rgb(0xa8, 0xa8, 0xa8))
                                                        .size(12.0),
                                                );
                                                if !st.ok && !has_installer {
                                                    ui.label(
                                                        RichText::new(kind.manual_instructions())
                                                            .monospace()
                                                            .color(TEXT)
                                                            .size(11.5),
                                                    );
                                                }
                                            });
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if st.ok {
                                                        ui.label(
                                                            RichText::new("Ready")
                                                                .color(GREEN)
                                                                .size(12.5)
                                                                .strong(),
                                                        );
                                                    } else if installing {
                                                        let is_this = active_name
                                                            .contains(kind.display_name());
                                                        let txt = if is_this {
                                                            "Installing…"
                                                        } else {
                                                            "Waiting"
                                                        };
                                                        ui.label(
                                                            RichText::new(txt)
                                                                .color(Color32::from_rgb(
                                                                    0xb0, 0xb0, 0xb0,
                                                                ))
                                                                .size(12.0),
                                                        );
                                                    } else if has_installer {
                                                        if ui.add(styled_button("Install")).clicked()
                                                        {
                                                            install_one = Some(kind);
                                                        }
                                                    } else if kind == ToolKind::Mpv {
                                                        if ui
                                                            .add(styled_button("Open mpv.io"))
                                                            .clicked()
                                                        {
                                                            setup::open_url(
                                                                "https://mpv.io/installation/",
                                                            );
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(6.0);
                            }
                        }
                        if let Some(kind) = install_one {
                            self.start_install(vec![kind], ctx.clone());
                        }

                        self.render_install_progress(ui, "modal_install_log", 150.0);

                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if self.installing_deps {
                                if ui.add(styled_button("Cancel")).clicked() {
                                    self.cancel_install();
                                }
                            } else {
                                if !missing.is_empty() && has_installer {
                                    if ui
                                        .add(accent_button("Install missing dependencies"))
                                        .clicked()
                                    {
                                        self.start_install(missing.clone(), ctx.clone());
                                    }
                                }
                                if show_direct_fallback
                                    && missing
                                        .iter()
                                        .any(|k| matches!(k, ToolKind::YtDlp | ToolKind::Deno))
                                {
                                    if ui
                                        .add(styled_button("Direct download (yt-dlp + deno)"))
                                        .clicked()
                                    {
                                        self.start_direct_download(missing, ctx.clone());
                                    }
                                }
                                if ui
                                    .add_enabled(
                                        !self.health_checking,
                                        styled_button("Check again"),
                                    )
                                    .clicked()
                                {
                                    self.check_health(ctx.clone());
                                }
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if !self.installing_deps {
                                    let close_label = if self.missing_tools().is_empty() {
                                        "Done"
                                    } else {
                                        "Maybe later"
                                    };
                                    if ui.add(styled_button(close_label)).clicked() {
                                        self.setup_modal_open = false;
                                    }
                                }
                            });
                        });
                    });
            });
    }

    fn apply_filter_and_sort(&self, mut videos: Vec<Video>) -> Vec<Video> {
        if self.hide_shorts {
            videos.retain(|v| v.is_live || v.duration.is_none_or(|d| d > 60.0));
        }
        match self.search_sort {
            SearchSort::Relevance => {}
            SearchSort::Newest => videos.sort_by_key(|v| std::cmp::Reverse(v.published.unwrap_or(0))),
            SearchSort::MostViewed => {
                videos.sort_by_key(|v| std::cmp::Reverse(v.view_count.unwrap_or(0)))
            }
            SearchSort::Longest => {
                videos.sort_by_key(|v| std::cmp::Reverse(v.duration.unwrap_or(0.0) as u64))
            }
        }
        videos
    }

    fn render_video_view(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let (title, status, raw_videos): (String, String, Vec<Video>) = match self.view {
            View::Search => {
                let status = if self.searching {
                    if self.results.is_empty() {
                        "Searching…".into()
                    } else {
                        "Loading more results…".into()
                    }
                } else if !self.search_error.is_empty() {
                    self.search_error.clone()
                } else if self.results.is_empty() {
                    "No results.".into()
                } else {
                    String::new()
                };
                (
                    format!("Results for “{}”", self.query),
                    status,
                    self.results.clone(),
                )
            }
            View::Channel => {
                let status = if self.channel_loading {
                    "Loading channel videos…".into()
                } else if !self.channel_error.is_empty() {
                    self.channel_error.clone()
                } else if self.channel_videos.is_empty() {
                    "No videos found.".into()
                } else {
                    String::new()
                };
                let t = if self.channel_title.is_empty() {
                    self.channel_id.clone()
                } else {
                    self.channel_title.clone()
                };
                (t, status, self.channel_videos.clone())
            }
            View::History => {
                let status = if self.data.history.is_empty() {
                    "Videos you play show up here.".into()
                } else {
                    String::new()
                };
                (
                    "Watch history".into(),
                    status,
                    self.data.history.iter().map(|h| h.video.clone()).collect(),
                )
            }
            View::Bookmarks => {
                let status = if self.data.bookmarks.is_empty() {
                    "Right-click a video to bookmark it.".into()
                } else {
                    String::new()
                };
                ("Bookmarks".into(), status, self.data.bookmarks.clone())
            }
            _ => {
                let status = if self.data.subscriptions.is_empty() {
                    "Add channels (or import subscriptions.csv) under Subscriptions to fill your feed."
                        .into()
                } else if self.feed_loading {
                    "Loading feed…".into()
                } else if let Some(feed) = &self.feed {
                    let mut notes = Vec::new();
                    if feed.fallback_count > 0 {
                        notes.push(format!(
                            "RSS unavailable for {} channel(s); used yt-dlp (dates are approximate).",
                            feed.fallback_count
                        ));
                    }
                    if !feed.errors.is_empty() {
                        notes.push(format!("Failed: {}", feed.errors.join("; ")));
                    }
                    notes.join(" ")
                } else {
                    String::new()
                };
                let vids = self
                    .feed
                    .as_ref()
                    .map(|f| f.videos.clone())
                    .unwrap_or_default();
                ("Latest from subscriptions".into(), status, vids)
            }
        };

        let videos = if matches!(self.view, View::Search | View::Channel) {
            self.apply_filter_and_sort(raw_videos)
        } else {
            raw_videos
        };

        // Toolbar
        ui.horizontal(|ui| {
            if self.view == View::Channel {
                if ui.add(styled_button("← Back")).clicked() {
                    let back = self.prev_view;
                    self.switch_view(back, &ctx);
                    return;
                }
                ui.add_space(6.0);
            }
            ui.label(RichText::new(&title).size(20.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.view == View::Home {
                    let resp = ui.add_enabled(!self.feed_loading, styled_button("Refresh"));
                    if resp.clicked() {
                        self.load_feed(ctx.clone());
                    }
                } else if self.view == View::Channel {
                    let cid = self.channel_id.clone();
                    let is_sub = self
                        .data
                        .subscriptions
                        .iter()
                        .any(|s| s.channel_id == cid);
                    if is_sub {
                        if ui.add(styled_button("Subscribed ✓")).clicked() {
                            if let Err(e) = self
                                .store
                                .update(|d| d.subscriptions.retain(|s| s.channel_id != cid))
                            {
                                self.show_toast(e, 8000, &ctx);
                            } else {
                                self.data = self.store.snapshot();
                                self.feed = None;
                                self.feed_generation += 1;
                                self.feed_loading = false;
                            }
                        }
                    } else if ui
                        .add_enabled(!self.submitting_sub, accent_button("Subscribe"))
                        .clicked()
                    {
                        self.subscribe(cid, ctx.clone());
                    }
                } else if self.view == View::History && !self.data.history.is_empty() {
                    if ui.add(styled_button("Clear history")).clicked() {
                        if let Err(e) = self.store.update(|d| d.history.clear()) {
                            self.show_toast(e, 8000, &ctx);
                        } else {
                            self.data = self.store.snapshot();
                        }
                    }
                }
            });
        });

        // Sort & Shorts filter bar on Search and Channel views
        if matches!(self.view, View::Search | View::Channel) {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Sort:").color(MUTED).size(12.5));
                egui::ComboBox::from_id_salt("sort_mode")
                    .selected_text(self.search_sort.label())
                    .show_ui(ui, |ui| {
                        for mode in [
                            SearchSort::Relevance,
                            SearchSort::Newest,
                            SearchSort::MostViewed,
                            SearchSort::Longest,
                        ] {
                            ui.selectable_value(&mut self.search_sort, mode, mode.label());
                        }
                    });
                ui.add_space(12.0);
                ui.checkbox(
                    &mut self.hide_shorts,
                    RichText::new("Hide Shorts (≤ 60s)").color(TEXT).size(12.5),
                );
            });
        }

        if !status.is_empty() {
            ui.add_space(4.0);
            ui.label(RichText::new(status).color(MUTED).size(13.5));
        }
        ui.add_space(12.0);

        let visible_count = videos.len().min(self.shown);
        let gap = 16.0;
        let row_spacing = 22.0;
        let avail_w = ui.available_width().max(240.0);
        let cols = ((avail_w + gap) / (250.0 + gap)).floor().max(1.0) as usize;
        let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(180.0);
        let card_h = (card_w * 9.0 / 16.0).round() + 78.0;
        let clip = ui.clip_rect();
        let overscan = 240.0;

        self.thumbs.begin_frame();
        for chunk in videos[..visible_count].chunks(cols) {
            let row_top = ui.cursor().min.y;
            let row_bottom = row_top + card_h;
            let in_view = row_bottom >= clip.min.y - overscan && row_top <= clip.max.y + overscan;
            if in_view {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for video in chunk {
                        self.request_thumb(video, &ctx);
                        self.render_card(ui, video, card_w);
                    }
                });
            } else {
                // Skip layout, painting, and thumbnail fetches for off-screen rows.
                ui.allocate_space(Vec2::new(avail_w, card_h));
            }
            ui.add_space(row_spacing);
        }

        ui.vertical_centered(|ui| {
            if videos.len() > self.shown {
                if ui.add(styled_button("Show more")).clicked() {
                    self.shown += PAGE;
                }
            } else if self.view == View::Search && !self.results.is_empty() && self.search_limit < 200
            {
                let label = if self.searching {
                    "Loading…"
                } else {
                    "Load more results"
                };
                if ui
                    .add_enabled(!self.searching, styled_button(label))
                    .clicked()
                {
                    self.load_more_search(ctx.clone());
                }
            } else if self.view == View::Channel
                && !self.channel_videos.is_empty()
                && self.channel_limit < 150
            {
                let label = if self.channel_loading {
                    "Loading…"
                } else {
                    "Load more videos"
                };
                if ui
                    .add_enabled(!self.channel_loading, styled_button(label))
                    .clicked()
                {
                    self.channel_limit += CHANNEL_STEP;
                    self.fetch_channel(ctx.clone());
                }
            }
        });
        ui.add_space(16.0);
    }

    fn render_card(&mut self, ui: &mut egui::Ui, video: &Video, width: f32) {
        let thumb_h = (width * 9.0 / 16.0).round();
        let is_bookmarked = self.data.bookmarks.iter().any(|b| b.id == video.id);
        let is_subscribed = video
            .channel_id
            .as_ref()
            .is_some_and(|cid| self.data.subscriptions.iter().any(|s| s.channel_id == *cid));
        let in_history = self.view == View::History;

        ui.allocate_ui_with_layout(
            Vec2::new(width, thumb_h + 78.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(width);

                // Thumbnail button
                let (thumb_rect, thumb_resp) =
                    ui.allocate_exact_size(Vec2::new(width, thumb_h), Sense::click());
                let painter = ui.painter();
                painter.rect_filled(thumb_rect, CornerRadius::same(12), SURFACE);
                if let Some(tex) = self.thumbs.get(&video.id) {
                    painter.image(
                        tex.id(),
                        thumb_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
                if thumb_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    painter.rect_filled(
                        thumb_rect,
                        CornerRadius::same(12),
                        Color32::from_black_alpha(70),
                    );
                    painter.rect_stroke(
                        thumb_rect,
                        CornerRadius::same(12),
                        Stroke::new(2.0, Color32::from_rgb(0x88, 0x88, 0x88)),
                        egui::StrokeKind::Inside,
                    );
                    let c = thumb_rect.center();
                    painter.circle_filled(c, 22.0, Color32::from_black_alpha(190));
                    painter.add(Shape::convex_polygon(
                        vec![
                            egui::pos2(c.x - 6.0, c.y - 9.0),
                            egui::pos2(c.x + 10.0, c.y),
                            egui::pos2(c.x - 6.0, c.y + 9.0),
                        ],
                        Color32::WHITE,
                        Stroke::NONE,
                    ));
                }
                if video.is_live {
                    let galley = painter.layout_no_wrap(
                        "● LIVE".to_string(),
                        FontId::proportional(11.0),
                        Color32::WHITE,
                    );
                    let pad = Vec2::new(6.0, 2.0);
                    let badge_size = galley.size() + pad * 2.0;
                    let badge_min = thumb_rect.max - badge_size - Vec2::new(6.0, 6.0);
                    let badge_rect = egui::Rect::from_min_size(badge_min, badge_size);
                    painter.rect_filled(
                        badge_rect,
                        CornerRadius::same(4),
                        Color32::from_rgb(0xcc, 0x18, 0x18),
                    );
                    painter.galley(badge_min + pad, galley, Color32::WHITE);
                } else if let Some(dur) = video.duration {
                    if dur > 0.0 {
                        let label = format_duration(dur);
                        let galley = painter.layout_no_wrap(
                            label,
                            FontId::proportional(11.5),
                            Color32::WHITE,
                        );
                        let pad = Vec2::new(5.0, 2.0);
                        let badge_size = galley.size() + pad * 2.0;
                        let badge_min = thumb_rect.max - badge_size - Vec2::new(6.0, 6.0);
                        let badge_rect = egui::Rect::from_min_size(badge_min, badge_size);
                        painter.rect_filled(
                            badge_rect,
                            CornerRadius::same(4),
                            Color32::from_black_alpha(205),
                        );
                        painter.galley(badge_min + pad, galley, Color32::WHITE);
                    }
                }

                if thumb_resp.clicked() {
                    self.pending_action = Some(PendingAction::Play(video.clone(), false));
                }
                let menu_fn = |ui: &mut egui::Ui, pending: &mut Option<PendingAction>| {
                    if ui.button("Play").clicked() {
                        *pending = Some(PendingAction::Play(video.clone(), false));
                        ui.close();
                    }
                    if ui.button("Audio only").clicked() {
                        *pending = Some(PendingAction::Play(video.clone(), true));
                        ui.close();
                    }
                    if let Some(cid) = &video.channel_id {
                        if ui.button("Open channel").clicked() {
                            *pending =
                                Some(PendingAction::OpenChannel(cid.clone(), video.channel.clone()));
                            ui.close();
                        }
                    }
                    if ui.button("Copy URL").clicked() {
                        *pending = Some(PendingAction::CopyUrl(video.id.clone()));
                        ui.close();
                    }
                    let bm_label = if is_bookmarked {
                        "Remove bookmark"
                    } else {
                        "Bookmark"
                    };
                    if ui.button(bm_label).clicked() {
                        *pending = Some(PendingAction::ToggleBookmark(video.clone()));
                        ui.close();
                    }
                    if let Some(cid) = &video.channel_id {
                        if !is_subscribed && ui.button("Subscribe to channel").clicked() {
                            *pending = Some(PendingAction::Subscribe(cid.clone()));
                            ui.close();
                        }
                    }
                    if in_history && ui.button("Remove from history").clicked() {
                        *pending = Some(PendingAction::RemoveHistory(video.id.clone()));
                        ui.close();
                    }
                };
                thumb_resp.context_menu(|ui| menu_fn(ui, &mut self.pending_action));

                ui.add_space(6.0);

                // Title (plays), clickable channel name (opens channel page), metadata + dots menu
                ui.horizontal_top(|ui| {
                    let text_w = (width - 28.0).max(100.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_w, 60.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(text_w);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let title_text = truncate_chars(&video.title, 72);
                            let t = ui.add(
                                egui::Label::new(
                                    RichText::new(title_text).color(TEXT).strong().size(13.5),
                                )
                                .wrap()
                                .sense(Sense::click()),
                            );
                            if t.clicked() {
                                self.pending_action =
                                    Some(PendingAction::Play(video.clone(), false));
                            }
                            t.context_menu(|ui| menu_fn(ui, &mut self.pending_action));

                            let c = ui.add(
                                egui::Label::new(
                                    RichText::new(&video.channel).color(MUTED).size(12.0),
                                )
                                .truncate()
                                .sense(Sense::click()),
                            );
                            if c.hovered() && video.channel_id.is_some() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if c.clicked() {
                                if let Some(cid) = &video.channel_id {
                                    self.pending_action = Some(PendingAction::OpenChannel(
                                        cid.clone(),
                                        video.channel.clone(),
                                    ));
                                } else {
                                    self.pending_action =
                                        Some(PendingAction::Play(video.clone(), false));
                                }
                            }
                            c.context_menu(|ui| menu_fn(ui, &mut self.pending_action));

                            let meta = format_meta(video);
                            if !meta.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(meta).color(MUTED).size(12.0),
                                    )
                                    .truncate(),
                                );
                            }
                        },
                    );

                    let dots_resp = ui.add(
                        egui::Button::new(RichText::new("⋮").color(TEXT).size(16.0))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .min_size(Vec2::new(22.0, 24.0)),
                    );
                    egui::Popup::menu(&dots_resp)
                        .id(Id::unique(("card_menu", &video.id, self.view as u8)))
                        .show(|ui| menu_fn(ui, &mut self.pending_action));
                });
            },
        );
    }

    fn render_subscriptions(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.label(RichText::new("Subscriptions").size(20.0).strong().color(TEXT));
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            let input_w = (ui.available_width() - 120.0).clamp(160.0, 520.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.sub_input)
                    .hint_text("Channel URL, @handle or UC… ID")
                    .desired_width(input_w)
                    .margin(Margin::symmetric(12, 7)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let clicked = ui
                .add_enabled(!self.submitting_sub, styled_button("Subscribe"))
                .clicked();
            if enter || clicked {
                let input = self.sub_input.clone();
                self.subscribe(input, ctx.clone());
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add(accent_button("Import subscriptions.csv")).clicked() {
                self.import_csv(&ctx);
            }
            if ui.add(styled_button("Export CSV")).clicked() {
                self.export_csv(&ctx);
            }
            if ui.add(styled_button("How to export from Google Takeout")).clicked() {
                setup::open_url("https://takeout.google.com/settings/takeout/custom/youtube");
            }
        });
        ui.label(
            RichText::new(
                "No login needed: export your YouTube subscriptions from Google Takeout as subscriptions.csv and import it here.",
            )
            .color(MUTED)
            .size(12.0),
        );

        ui.add_space(14.0);
        let subs = self.data.subscriptions.clone();
        if subs.is_empty() {
            ui.label(
                RichText::new(
                    "No subscriptions yet. Paste a channel URL / @handle above or import subscriptions.csv.",
                )
                .color(MUTED),
            );
            return;
        }

        let row_w = ui.available_width().min(640.0);
        let mut to_remove = None;
        let mut to_open = None;
        for sub in subs {
            ui.allocate_ui(Vec2::new(row_w, 46.0), |ui| {
                ui.set_width(row_w);
                ui.horizontal_centered(|ui| {
                    ui.vertical(|ui| {
                        let name_resp = ui.add(
                            egui::Label::new(RichText::new(&sub.title).color(TEXT).strong())
                                .sense(Sense::click()),
                        );
                        if name_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if name_resp.clicked() {
                            to_open = Some((sub.channel_id.clone(), sub.title.clone()));
                        }
                        ui.label(RichText::new(&sub.channel_id).color(MUTED).size(11.5));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(styled_button("Remove")).clicked() {
                            to_remove = Some(sub.channel_id.clone());
                        }
                        if ui.add(styled_button("Open")).clicked() {
                            to_open = Some((sub.channel_id.clone(), sub.title.clone()));
                        }
                    });
                });
            });
            ui.separator();
        }
        if let Some((cid, title)) = to_open {
            self.open_channel(cid, title, &ctx);
        }
        if let Some(cid) = to_remove {
            if let Err(e) = self.store.update(|d| d.subscriptions.retain(|s| s.channel_id != cid)) {
                self.show_toast(e, 8000, &ctx);
            } else {
                self.data = self.store.snapshot();
                self.feed = None;
                self.feed_generation += 1;
                self.feed_loading = false;
            }
        }
    }

    fn render_settings(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.set_max_width(640.0);
        ui.label(RichText::new("Settings").size(20.0).strong().color(TEXT));
        ui.add_space(16.0);

        ui.label(RichText::new("System health").size(15.0).strong().color(TEXT));
        ui.add_space(6.0);
        let missing = self.missing_tools();
        let has_installer = setup::has_installer();

        let mut install_one: Option<ToolKind> = None;
        let installing = self.installing_deps;
        if self.health_checking && self.health.is_none() {
            ui.label(RichText::new("Checking…").color(MUTED));
        } else if let Some(h) = &self.health {
            let rows = [
                ("yt-dlp", &h.ytdlp, Some(ToolKind::YtDlp)),
                ("deno", &h.deno, Some(ToolKind::Deno)),
                ("mpv", &h.mpv, Some(ToolKind::Mpv)),
                ("ffmpeg", &h.ffmpeg, None),
            ];
            for (name, st, kind) in rows {
                ui.horizontal(|ui| {
                    let color = if st.ok { GREEN } else { ACCENT };
                    let mark = if st.ok { "✓" } else { "✗" };
                    ui.allocate_ui(Vec2::new(82.0, 20.0), |ui| {
                        ui.label(RichText::new(format!("{mark} {name}")).color(color).strong());
                    });
                    ui.add(egui::Label::new(RichText::new(&st.detail).color(MUTED).size(12.5)).wrap());
                    if let Some(k) = kind {
                        if !st.ok && has_installer {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add_enabled(!installing, styled_button("Install"))
                                    .clicked()
                                {
                                    install_one = Some(k);
                                }
                            });
                        }
                    }
                });
                ui.separator();
            }
        }
        if let Some(k) = install_one {
            self.start_install(vec![k], ctx.clone());
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if self.installing_deps {
                if ui.add(styled_button("Cancel")).clicked() {
                    self.cancel_install();
                }
            } else {
                if ui
                    .add_enabled(!self.health_checking, styled_button("Check again"))
                    .clicked()
                {
                    self.check_health(ctx.clone());
                }
                if !missing.is_empty() && has_installer {
                    if ui.add(accent_button("Install missing")).clicked() {
                        self.start_install(missing.clone(), ctx.clone());
                    }
                }
                if cfg!(windows)
                    && missing
                        .iter()
                        .any(|k| matches!(k, ToolKind::YtDlp | ToolKind::Deno))
                {
                    if ui
                        .add(styled_button("Direct download (yt-dlp + deno)"))
                        .clicked()
                    {
                        self.start_direct_download(missing, ctx.clone());
                    }
                }
            }
        });
        self.render_install_progress(ui, "settings_install_log", 180.0);

        ui.add_space(24.0);
        ui.label(RichText::new("Playback").size(15.0).strong().color(TEXT));
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.allocate_ui(Vec2::new(160.0, 22.0), |ui| {
                ui.label(RichText::new("Max resolution").color(TEXT));
            });
            egui::ComboBox::from_id_salt("max_res")
                .selected_text(if self.settings_max_res == "best" {
                    "Best".to_string()
                } else {
                    format!("{}p", self.settings_max_res)
                })
                .show_ui(ui, |ui| {
                    for (val, label) in [
                        ("720", "720p"),
                        ("1080", "1080p"),
                        ("1440", "1440p"),
                        ("2160", "2160p"),
                        ("best", "Best"),
                    ] {
                        ui.selectable_value(&mut self.settings_max_res, val.to_string(), label);
                    }
                });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.allocate_ui(Vec2::new(160.0, 22.0), |ui| {
                ui.label(RichText::new("Buffer cache (MiB)").color(TEXT));
            });
            ui.add(
                egui::DragValue::new(&mut self.settings_cache_mb)
                    .range(0..=512)
                    .speed(1.0)
                    .suffix(" MiB"),
            );
            for (preset, label) in [(16, "16"), (24, "24"), (48, "48"), (96, "96"), (0, "Auto")] {
                let selected = self.settings_cache_mb == preset;
                let btn = egui::Button::new(RichText::new(label).color(TEXT).size(12.0))
                    .fill(if selected { HOVER } else { SURFACE })
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(6));
                if ui.add(btn).clicked() {
                    self.settings_cache_mb = preset;
                }
            }
        });
        let cache_hint = if self.settings_cache_mb == 0 {
            "Uses mpv's default (~150 MiB ahead buffer)."
        } else {
            "Lower values save RAM (24 MiB ≈ 30s at 1080p; back-buffer = 1/3)."
        };
        ui.label(RichText::new(cache_hint).color(MUTED).size(12.0));

        ui.add_space(10.0);
        ui.checkbox(
            &mut self.settings_sleep,
            RichText::new("Sleep while playing (free ~250 MB RAM; auto-reopen when mpv closes)")
                .color(TEXT),
        );
        ui.add_space(4.0);
        ui.checkbox(
            &mut self.settings_resume,
            RichText::new("Resume videos where you left off (saves mpv watch-later positions)")
                .color(TEXT),
        );

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.allocate_ui(Vec2::new(160.0, 22.0), |ui| {
                ui.label(RichText::new("Graphics backend").color(TEXT));
            });
            egui::ComboBox::from_id_salt("gfx_backend")
                .selected_text(if self.settings_renderer == "gl" {
                    "OpenGL (lower RAM on Intel)"
                } else {
                    "DirectX 12 (default)"
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.settings_renderer,
                        "dx12".to_string(),
                        "DirectX 12 (default)",
                    );
                    ui.selectable_value(
                        &mut self.settings_renderer,
                        "gl".to_string(),
                        "OpenGL (lower RAM on Intel)",
                    );
                });
        });
        ui.label(
            RichText::new("Takes effect after restarting YT Lite (OpenGL can save ~100+ MB on Intel laptops).")
                .color(MUTED)
                .size(12.0),
        );

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.allocate_ui(Vec2::new(160.0, 22.0), |ui| {
                ui.label(RichText::new("YouTube cookies").color(TEXT));
            });
            let sel_label = match self.settings_cookies_source.as_str() {
                "firefox" => "Firefox (recommended)",
                "edge" => "Edge",
                "chrome" => "Chrome",
                "brave" => "Brave",
                "file" => "cookies.txt file",
                _ => "None (default)",
            };
            egui::ComboBox::from_id_salt("yt_cookies")
                .selected_text(sel_label)
                .show_ui(ui, |ui| {
                    for (val, label) in [
                        ("", "None (default)"),
                        ("firefox", "Firefox (recommended)"),
                        ("edge", "Edge"),
                        ("chrome", "Chrome"),
                        ("brave", "Brave"),
                        ("file", "cookies.txt file"),
                    ] {
                        ui.selectable_value(&mut self.settings_cookies_source, val.to_string(), label);
                    }
                });
        });
        if self.settings_cookies_source == "file" {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings_cookies_file)
                        .desired_width(480.0)
                        .hint_text("Path to Netscape-format cookies.txt"),
                );
                if ui.add(styled_button("Browse…")).clicked() {
                    if let Some(p) = csv_io::pick_open_txt() {
                        self.settings_cookies_file = p.display().to_string();
                    }
                }
            });
        }
        ui.label(
            RichText::new("Only needed if YouTube asks 'Sign in to confirm you're not a bot' (common on cafe/VPN IPs).")
                .color(MUTED)
                .size(12.0),
        );

        ui.add_space(12.0);
        ui.label(RichText::new("Extra mpv flags (one per line)").color(TEXT));
        ui.add(
            egui::TextEdit::multiline(&mut self.settings_flags)
                .desired_rows(4)
                .desired_width(600.0)
                .hint_text("--keep-open=yes")
                .font(egui::TextStyle::Monospace),
        );

        ui.add_space(20.0);
        ui.label(RichText::new("Binaries").size(15.0).strong().color(TEXT));
        ui.add_space(6.0);
        ui.label(RichText::new("yt-dlp path").color(TEXT));
        ui.add(
            egui::TextEdit::singleline(&mut self.settings_ytdlp)
                .desired_width(600.0)
                .hint_text("Empty = find automatically"),
        );
        ui.add_space(8.0);
        ui.label(RichText::new("mpv path").color(TEXT));
        ui.add(
            egui::TextEdit::singleline(&mut self.settings_mpv)
                .desired_width(600.0)
                .hint_text("Empty = find automatically"),
        );

        ui.add_space(12.0);
        if ui.add(accent_button("Save settings")).clicked() {
            let candidate = Settings {
                max_res: self.settings_max_res.clone(),
                cache_mb: self.settings_cache_mb,
                sleep_when_playing: self.settings_sleep,
                resume_playback: self.settings_resume,
                renderer: self.settings_renderer.clone(),
                cookies_source: self.settings_cookies_source.clone(),
                cookies_file: self.settings_cookies_file.clone(),
                extra_mpv_flags: self.settings_flags.lines().map(String::from).collect(),
                ytdlp_path: self.settings_ytdlp.clone(),
                mpv_path: self.settings_mpv.clone(),
            };
            match candidate.validated() {
                Ok(valid) => match self.store.update(|d| d.settings = valid.clone()) {
                    Ok(()) => {
                        self.data.settings = valid.clone();
                        self.settings_max_res = valid.max_res;
                        self.settings_cache_mb = valid.cache_mb;
                        self.settings_sleep = valid.sleep_when_playing;
                        self.settings_resume = valid.resume_playback;
                        self.settings_renderer = valid.renderer;
                        self.settings_cookies_source = valid.cookies_source;
                        self.settings_cookies_file = valid.cookies_file;
                        self.settings_flags = valid.extra_mpv_flags.join("\n");
                        self.settings_ytdlp = valid.ytdlp_path;
                        self.settings_mpv = valid.mpv_path;
                        self.show_toast("Settings saved", 3000, &ctx);
                        self.check_health(ctx.clone());
                    }
                    Err(e) => self.show_toast(e, 8000, &ctx),
                },
                Err(e) => self.show_toast(e, 8000, &ctx),
            }
        }

        ui.add_space(24.0);
        ui.label(RichText::new("Maintenance").size(15.0).strong().color(TEXT));
        ui.add_space(6.0);
        if ui
            .add_enabled(!self.updating_ytdlp, styled_button("Update yt-dlp"))
            .clicked()
        {
            self.update_ytdlp(ctx);
        }
        if !self.update_output.is_empty() {
            ui.add_space(8.0);
            Frame::new()
                .fill(SURFACE)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(&self.update_output)
                            .monospace()
                            .color(TEXT)
                            .size(12.0),
                    );
                });
        }
    }

    fn render_toast(&self, ctx: &egui::Context) {
        let Some((msg, _)) = &self.toast else { return };
        egui::Area::new(Id::unique("toast"))
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(0x33, 0x33, 0x33))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(460.0);
                        ui.label(RichText::new(msg).color(TEXT).size(13.0));
                    });
            });
    }
}

impl eframe::App for YtLiteApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_messages(&ctx);

        let is_player = self.view == View::Player;
        let fullscreen = is_player && self.player_fullscreen;

        // '/' focuses search when not typing in an input
        if !fullscreen
            && !self.setup_modal_open
            && !ctx.egui_wants_keyboard_input()
            && ctx.input(|i| i.key_pressed(egui::Key::Slash) && !i.modifiers.any())
        {
            self.focus_search = true;
        }

        if !fullscreen {
            self.render_header(ui);
            self.render_sidebar(ui);
        }

        if is_player {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(Color32::BLACK).inner_margin(Margin::ZERO))
                .show(ui, |ui| {
                    self.render_player_view(ui);
                });
        } else {
            if let Some(p) = &mut self.embedded {
                p.set_visible(false);
            }
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG).inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 8,
                    bottom: 20,
                }))
                .show(ui, |ui| {
                    let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
                    if self.scroll_top {
                        scroll = scroll.vertical_scroll_offset(0.0);
                        self.scroll_top = false;
                    }
                    scroll.show(ui, |ui| {
                        self.render_setup_banner(ui);
                        match self.view {
                            View::Subscriptions => self.render_subscriptions(ui),
                            View::Settings => self.render_settings(ui),
                            _ => self.render_video_view(ui),
                        }
                        ui.add_space(20.0);
                    });
                });
        }

        self.run_pending_action(&ctx);
        self.render_setup_modal(&ctx);
        self.render_toast(&ctx);
    }
}

fn shorten_status(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("Downloading ") {
        if rest.starts_with("http://") || rest.starts_with("https://") {
            if let Some(file) = rest.rsplit('/').next().filter(|s| !s.is_empty()) {
                return format!("Downloading {file}…");
            }
        }
    }
    trimmed.to_string()
}

fn styled_button(label: &str) -> egui::Button<'_> {
    // Let theme visuals drive inactive / hovered / active fill & border so buttons respond crisply.
    egui::Button::new(RichText::new(label).color(TEXT).size(13.5))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 32.0))
}

fn accent_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(Color32::WHITE).strong().size(13.5))
        .fill(Color32::from_rgb(0xc8, 0x28, 0x28))
        .stroke(Stroke::new(1.0, Color32::from_rgb(0xe8, 0x45, 0x45)))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 32.0))
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = Color32::from_rgb(0x18, 0x18, 0x18);
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.extreme_bg_color = SURFACE;
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x20, 0x20, 0x20);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x20, 0x20, 0x20);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3f, 0x3f, 0x3f));
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x36, 0x36, 0x36);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x36, 0x36, 0x36);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x78, 0x78, 0x78));
    visuals.widgets.hovered.expansion = 0.0;
    visuals.widgets.active.bg_fill = Color32::from_rgb(0x4c, 0x4c, 0x4c);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x4c, 0x4c, 0x4c);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xa0, 0xa0, 0xa0));
    visuals.widgets.active.expansion = 0.0;
    visuals.selection.bg_fill = Color32::from_rgb(0x3e, 0xa6, 0xff).linear_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0x3e, 0xa6, 0xff));
    visuals.override_text_color = Some(TEXT);
    ctx.set_visuals(visuals);
}

fn decode_thumbnail(bytes: &[u8]) -> Option<ColorImage> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

fn load_app_icon() -> Option<egui::IconData> {
    let png = include_bytes!("../../src-tauri/icons/icon.png");
    let img = image::load_from_memory(png).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn format_duration(total: f64) -> String {
    let s = total.floor() as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    if h > 0 {
        format!("{h}:{m:02}:{:02}", s % 60)
    } else {
        format!("{m}:{:02}", s % 60)
    }
}

fn format_compact(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        if n >= 10_000 {
            format!("{}K", n / 1_000)
        } else {
            format!("{:.1}K", n as f64 / 1_000.0)
        }
    } else {
        n.to_string()
    }
}

fn format_ago(unix: i64) -> String {
    let diff = unix_now() - unix;
    if diff < 60 {
        return "just now".into();
    }
    let units = [
        ("year", 31_536_000),
        ("month", 2_592_000),
        ("week", 604_800),
        ("day", 86_400),
        ("hour", 3_600),
        ("minute", 60),
    ];
    for (name, size) in units {
        if diff >= size {
            let count = diff / size;
            return if count == 1 {
                format!("1 {name} ago")
            } else {
                format!("{count} {name}s ago")
            };
        }
    }
    "just now".into()
}

fn format_meta(video: &Video) -> String {
    let mut parts = Vec::new();
    if let Some(v) = video.view_count {
        if video.is_live {
            parts.push(format!("{} watching", format_compact(v)));
        } else {
            parts.push(format!("{} views", format_compact(v)));
        }
    } else if video.is_live {
        parts.push("Live now".into());
    }
    if let Some(p) = video.published {
        parts.push(format_ago(p));
    }
    parts.join(" · ")
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_download_urls() {
        assert_eq!(
            shorten_status("Downloading https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe"),
            "Downloading yt-dlp.exe…"
        );
        assert_eq!(shorten_status("Extracting archive…"), "Extracting archive…");
    }
}

fn startup_log_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_DIR_NAME)
        .join("startup.log")
}

fn log_startup(msg: &str) {
    let path = startup_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let line = format!("[{}] {msg}\n", unix_now());
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn show_error_dialog(title: &str, message: &str) {
    log_startup(&format!("{title}: {message}"));
    #[cfg(windows)]
    {
        extern "system" {
            fn MessageBoxW(
                hwnd: *mut std::ffi::c_void,
                text: *const u16,
                caption: *const u16,
                utype: u32,
            ) -> i32;
        }
        const MB_OK: u32 = 0x0;
        const MB_ICONERROR: u32 = 0x10;
        let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        let cap: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {message}");
    }
}

fn build_viewport() -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("YT Lite")
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([640.0, 420.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    viewport
}

fn build_wgpu_options(use_vulkan: bool) -> eframe::egui_wgpu::WgpuConfiguration {
    let mut cfg = eframe::egui_wgpu::WgpuConfiguration::default();
    if cfg!(windows) && !use_vulkan {
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut create_new) = cfg.wgpu_setup {
            // Avoid probing Vulkan on Windows: older Intel drivers (igvk64.dll) can segfault
            // natively during instance initialization before Rust can catch or log anything.
            create_new.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
        }
    }
    cfg
}

fn main() {
    // Capture panics into startup.log + a native dialog instead of silently exiting.
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("{info}");
        show_error_dialog(
            "YT Lite failed to start",
            &format!("{msg}\n\nLog: {}", startup_log_path().display()),
        );
    }));

    // Headless sleep watcher: exits before creating any window or GPU context (~15 MB max).
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(player::WATCH_FLAG) {
        player::run_watcher(&args[2..]);
        return;
    }

    let force_gl = args.iter().any(|a| a == "--gl");
    let force_dx12 = args.iter().any(|a| a == "--dx12");
    let force_vulkan = args.iter().any(|a| a == "--vulkan");
    let saved_gl = if !force_gl && !force_dx12 && !force_vulkan {
        dirs::data_dir()
            .and_then(|d| fs::read(d.join(APP_DIR_NAME).join("data.json")).ok())
            .and_then(|b| serde_json::from_slice::<Data>(&b).ok())
            .is_some_and(|d| d.settings.renderer == "gl")
    } else {
        false
    };
    let primary = if force_gl || saved_gl {
        eframe::Renderer::Glow
    } else {
        eframe::Renderer::Wgpu
    };

    let options = eframe::NativeOptions {
        viewport: build_viewport(),
        renderer: primary,
        wgpu_options: build_wgpu_options(force_vulkan),
        ..Default::default()
    };

    if let Err(err) = eframe::run_native(
        "YT Lite",
        options,
        Box::new(|cc| match YtLiteApp::new(cc) {
            Ok(app) => Ok(Box::new(app)),
            Err(e) => Err(e.into()),
        }),
    ) {
        log_startup(&format!("Renderer {primary:?} failed: {err}"));
        // Respawn with --gl instead of creating a second winit EventLoop in the same process.
        if !force_gl && !force_dx12 && !force_vulkan {
            if let Ok(exe) = std::env::current_exe() {
                if std::process::Command::new(exe).arg("--gl").spawn().is_ok() {
                    return;
                }
            }
        }
        show_error_dialog(
            "YT Lite could not start",
            &format!("{err}\n\nLog: {}", startup_log_path().display()),
        );
    }
}
