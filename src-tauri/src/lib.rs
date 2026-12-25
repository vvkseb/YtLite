mod player;
mod store;
mod tools;
mod youtube;

use serde::Serialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{Data, Settings, Store, Subscription, Video};
use tauri::{AppHandle, Manager, State};

type CmdResult<T> = Result<T, String>;

struct Http(reqwest::Client);

#[tauri::command]
fn get_state(store: State<'_, Store>) -> Data {
    store.snapshot()
}

#[derive(Serialize)]
struct Health {
    ytdlp: tools::ToolStatus,
    mpv: tools::ToolStatus,
    deno: tools::ToolStatus,
}

#[tauri::command]
async fn health(store: State<'_, Store>) -> CmdResult<Health> {
    let s = store.snapshot().settings;
    let (ytdlp, mpv, deno) = futures::join!(
        tools::check("yt-dlp", &s.ytdlp_path),
        tools::check("mpv", &s.mpv_path),
        tools::check("deno", ""),
    );
    Ok(Health { ytdlp, mpv, deno })
}

#[tauri::command]
fn save_settings(store: State<'_, Store>, settings: Settings) -> CmdResult<Settings> {
    let settings = settings.validated()?;
    store.update(|d| d.settings = settings.clone())?;
    Ok(settings)
}

#[derive(Serialize)]
struct UpdateResult {
    success: bool,
    output: String,
}

#[tauri::command]
async fn update_ytdlp(store: State<'_, Store>) -> CmdResult<UpdateResult> {
    let bin = tools::resolve("yt-dlp", &store.snapshot().settings.ytdlp_path)?;
    let out = tools::run(&bin, &["-U"], 180).await?;
    Ok(UpdateResult {
        success: out.success,
        output: format!("{}{}", out.stdout, out.stderr).trim().to_string(),
    })
}

#[tauri::command]
async fn search(store: State<'_, Store>, query: String) -> CmdResult<Vec<Video>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let bin = tools::resolve("yt-dlp", &store.snapshot().settings.ytdlp_path)?;
    youtube::search(&bin, query).await
}

#[tauri::command]
async fn fetch_feed(store: State<'_, Store>, http: State<'_, Http>) -> CmdResult<youtube::Feed> {
    let data = store.snapshot();
    let ytdlp = tools::resolve("yt-dlp", &data.settings.ytdlp_path).ok();
    Ok(youtube::feed(&http.0, ytdlp, data.subscriptions).await)
}

#[tauri::command]
async fn add_subscription(
    store: State<'_, Store>,
    http: State<'_, Http>,
    input: String,
) -> CmdResult<Subscription> {
    let settings = store.snapshot().settings;
    let ytdlp = || tools::resolve("yt-dlp", &settings.ytdlp_path);
    let sub = match youtube::parse_channel_input(&input)? {
        youtube::ChannelInput::Url(url) => youtube::resolve_channel(&ytdlp()?, &url).await?,
        youtube::ChannelInput::Id(id) => match youtube::fetch_rss(&http.0, &id).await {
            Ok((title, _)) => Subscription { channel_id: id, title },
            // RSS is flaky; yt-dlp also confirms the channel exists.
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

#[tauri::command]
fn remove_subscription(store: State<'_, Store>, channel_id: String) -> CmdResult<()> {
    store.update(|d| d.subscriptions.retain(|s| s.channel_id != channel_id))
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn sanitize_video(mut video: Video) -> CmdResult<Video> {
    if !youtube::is_video_id(&video.id) {
        return Err("Invalid video ID".into());
    }
    video.thumbnail = youtube::thumbnail(&video.id);
    Ok(video)
}

#[tauri::command]
async fn play(
    app: AppHandle,
    store: State<'_, Store>,
    video: Video,
    audio_only: bool,
) -> CmdResult<()> {
    let video = sanitize_video(video)?;
    let log_dir = app.path().app_cache_dir().map_err(|e| e.to_string())?;
    let settings = store.snapshot().settings;
    let id = video.id.clone();
    let title = video.title.clone();
    tauri::async_runtime::spawn_blocking(move || {
        player::launch(app, &settings, log_dir, &id, title, audio_only)
    })
    .await
    .map_err(|e| e.to_string())??;
    store.update(|d| d.record_watch(video, now()))
}

/// Returns true if the video is bookmarked afterwards.
#[tauri::command]
fn toggle_bookmark(store: State<'_, Store>, video: Video) -> CmdResult<bool> {
    let video = sanitize_video(video)?;
    store.update(|d| {
        let before = d.bookmarks.len();
        d.bookmarks.retain(|b| b.id != video.id);
        let added = before == d.bookmarks.len();
        if added {
            d.bookmarks.insert(0, video);
        }
        added
    })
}

/// Remove one history entry, or all of them when `id` is None.
#[tauri::command]
fn remove_history(store: State<'_, Store>, id: Option<String>) -> CmdResult<()> {
    store.update(|d| match id {
        Some(id) => d.history.retain(|h| h.video.id != id),
        None => d.history.clear(),
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            app.manage(Store::load(app.path().app_data_dir()?)?);
            app.manage(Http(
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(15))
                    .user_agent("Mozilla/5.0 (compatible; yt-lite/0.1)")
                    .build()?,
            ));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            health,
            save_settings,
            update_ytdlp,
            search,
            fetch_feed,
            add_subscription,
            remove_subscription,
            play,
            toggle_bookmark,
            remove_history,
        ])
        .run(tauri::generate_context!())
        .expect("error while running YT Lite");
}
