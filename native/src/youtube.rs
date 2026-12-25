//! Search, channel resolution and subscription feeds.

use crate::{
    store::{Subscription, Video},
    tools,
};
use futures::{stream, StreamExt};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

const FEED_LIMIT: usize = 300;

pub fn is_video_id(s: &str) -> bool {
    s.len() == 11 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_channel_id(s: &str) -> bool {
    s.len() == 24
        && s.starts_with("UC")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

pub fn thumbnail(id: &str) -> String {
    format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")
}

/// Parse `--flat-playlist --dump-json` output (one JSON object per line).
pub fn parse_flat(stdout: &str) -> Vec<Video> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|v| {
            let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
            let id = text("id").filter(|id| is_video_id(id))?;
            let is_live = v.get("is_live").and_then(Value::as_bool) == Some(true)
                || v.get("live_status").and_then(Value::as_str) == Some("is_live");
            Some(Video {
                title: text("title").unwrap_or_else(|| "(untitled)".into()),
                channel: text("channel").or_else(|| text("uploader")).unwrap_or_default(),
                channel_id: text("channel_id").filter(|c| is_channel_id(c)),
                duration: v.get("duration").and_then(Value::as_f64),
                view_count: v.get("view_count").and_then(Value::as_u64),
                published: v.get("timestamp").and_then(Value::as_i64),
                thumbnail: thumbnail(&id),
                id,
                is_live,
            })
        })
        .collect()
}

pub struct SearchPage {
    pub videos: Vec<Video>,
    pub continuation: Option<String>,
}

fn parse_duration_text(s: &str) -> Option<f64> {
    let mut total: u64 = 0;
    for part in s.trim().split(':') {
        let v: u64 = part.parse().ok()?;
        total = total.checked_mul(60)?.checked_add(v)?;
    }
    Some(total as f64)
}

fn parse_view_count_text(s: &str) -> Option<u64> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

fn parse_relative_published(s: &str, now: i64) -> Option<i64> {
    let s = s.to_ascii_lowercase();
    let mut parts = s.split_whitespace();
    let mut num: Option<i64> = None;
    let mut unit: Option<&str> = None;
    while let Some(tok) = parts.next() {
        if num.is_none() {
            if let Ok(n) = tok.parse::<i64>() {
                num = Some(n);
                unit = parts.next();
                break;
            }
        }
    }
    let (n, u) = (num?, unit?);
    let secs = if u.starts_with("sec") {
        1
    } else if u.starts_with("min") {
        60
    } else if u.starts_with("hour") {
        3600
    } else if u.starts_with("day") {
        86_400
    } else if u.starts_with("week") {
        604_800
    } else if u.starts_with("month") {
        2_592_000
    } else if u.starts_with("year") {
        31_536_000
    } else {
        return None;
    };
    Some(now.saturating_sub(n.saturating_mul(secs)))
}

fn run_text(v: &Value, key: &str) -> Option<String> {
    let node = v.get(key)?;
    if let Some(s) = node.get("simpleText").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    if let Some(runs) = node.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

/// Parse YouTube InnerTube `/youtubei/v1/search` JSON response (initial or continuation).
pub fn parse_innertube_search(body: &str, now: i64) -> Result<SearchPage, String> {
    let root: Value = serde_json::from_str(body).map_err(|e| format!("Invalid search JSON: {e}"))?;
    let sections = root
        .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .or_else(|| {
            root.pointer("/onResponseReceivedCommands/0/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
        });

    let Some(sections) = sections else {
        return Err("Unexpected search response shape".into());
    };

    let mut videos = Vec::new();
    let mut continuation = None;

    for section in sections {
        if let Some(tok) = section
            .pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
            .and_then(Value::as_str)
        {
            continuation = Some(tok.to_string());
        }
        let Some(items) = section
            .pointer("/itemSectionRenderer/contents")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for item in items {
            let Some(v) = item.get("videoRenderer") else {
                continue;
            };
            let Some(id) = v.get("videoId").and_then(Value::as_str).filter(|id| is_video_id(id)) else {
                continue;
            };
            let title = run_text(v, "title").unwrap_or_else(|| "(untitled)".into());
            let channel = run_text(v, "ownerText")
                .or_else(|| run_text(v, "longBylineText"))
                .unwrap_or_default();
            let channel_id = v
                .pointer("/ownerText/runs/0/navigationEndpoint/browseEndpoint/browseId")
                .or_else(|| v.pointer("/longBylineText/runs/0/navigationEndpoint/browseEndpoint/browseId"))
                .and_then(Value::as_str)
                .filter(|c| is_channel_id(c))
                .map(String::from);
            let duration = run_text(v, "lengthText").and_then(|s| parse_duration_text(&s));
            let view_text = run_text(v, "viewCountText");
            let has_live_badge = v
                .get("badges")
                .and_then(Value::as_array)
                .is_some_and(|badges| {
                    badges.iter().any(|b| {
                        let style = b.pointer("/metadataBadgeRenderer/style").and_then(Value::as_str);
                        let label = b.pointer("/metadataBadgeRenderer/label").and_then(Value::as_str);
                        style == Some("BADGE_STYLE_TYPE_LIVE_NOW")
                            || label.is_some_and(|l| l.eq_ignore_ascii_case("LIVE"))
                    })
                });
            let is_live = has_live_badge
                || view_text
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains("watching"));
            let view_count = view_text.and_then(|s| parse_view_count_text(&s));
            let published =
                run_text(v, "publishedTimeText").and_then(|s| parse_relative_published(&s, now));

            videos.push(Video {
                id: id.to_string(),
                title,
                channel,
                channel_id,
                duration,
                view_count,
                published,
                thumbnail: thumbnail(id),
                is_live,
            });
        }
    }

    Ok(SearchPage {
        videos,
        continuation,
    })
}

/// Fast direct HTTP search via YouTube's public InnerTube endpoint (~0.4-1.4s, no Python/yt-dlp boot).
pub async fn search_fast(
    http: &reqwest::Client,
    query: &str,
    continuation: Option<&str>,
) -> Result<SearchPage, String> {
    let mut payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250101.00.00",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    if let Some(tok) = continuation {
        payload["continuation"] = Value::String(tok.to_string());
    } else {
        payload["query"] = Value::String(query.to_string());
    }

    let body_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let body = http
        .post("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
        .header("content-type", "application/json")
        .body(body_bytes)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    parse_innertube_search(&body, now)
}

pub async fn search_n(ytdlp: &PathBuf, query: &str, limit: usize) -> Result<Vec<Video>, String> {
    let target = format!("ytsearch{limit}:{query}");
    let out = tools::run(
        ytdlp,
        &["--flat-playlist", "--dump-json", "--no-warnings", "--", &target],
        60,
    )
    .await?;
    let videos = parse_flat(&out.stdout);
    if videos.is_empty() && !out.success {
        return Err(out.error_line());
    }
    Ok(videos)
}

pub enum ChannelInput {
    Id(String),
    Url(String),
}

/// Accept a channel ID, @handle, or YouTube URL. Other hosts are refused.
pub fn parse_channel_input(input: &str) -> Result<ChannelInput, String> {
    let input = input.trim();
    if is_channel_id(input) {
        return Ok(ChannelInput::Id(input.into()));
    }
    let full = if input.starts_with('@') {
        format!("https://www.youtube.com/{input}")
    } else if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let url = url::Url::parse(&full).map_err(|_| "Not a valid channel URL or ID".to_string())?;
    let host = url.host_str().unwrap_or("");
    let youtube = ["youtube.com", "www.youtube.com", "m.youtube.com", "youtu.be"];
    if !matches!(url.scheme(), "http" | "https") || !youtube.contains(&host) {
        return Err("Paste a youtube.com channel URL, @handle or UC… channel ID".into());
    }
    let mut parts = url.path().split('/').filter(|p| !p.is_empty());
    if parts.next() == Some("channel") {
        if let Some(id) = parts.next().filter(|id| is_channel_id(id)) {
            return Ok(ChannelInput::Id(id.into()));
        }
    }
    Ok(ChannelInput::Url(url.into()))
}

pub fn parse_channel_json(stdout: &str) -> Result<Subscription, String> {
    let v: Value = serde_json::from_str(stdout).map_err(|e| format!("Bad yt-dlp output: {e}"))?;
    let entry = v.get("entries").and_then(Value::as_array).and_then(|e| e.first());
    let channel_id = v["channel_id"]
        .as_str()
        .or_else(|| entry.and_then(|e| e["channel_id"].as_str()))
        .filter(|c| is_channel_id(c))
        .ok_or("No channel found at that URL")?;
    let title = v["channel"]
        .as_str()
        .or_else(|| v["uploader"].as_str())
        .or_else(|| entry.and_then(|e| e["channel"].as_str().or_else(|| e["uploader"].as_str())))
        .unwrap_or(channel_id);
    Ok(Subscription { channel_id: channel_id.into(), title: title.into() })
}

pub async fn resolve_channel(ytdlp: &PathBuf, url: &str) -> Result<Subscription, String> {
    let out = tools::run(
        ytdlp,
        &["--flat-playlist", "--playlist-end", "1", "-J", "--no-warnings", "--", url],
        60,
    )
    .await?;
    if !out.success {
        return Err(out.error_line());
    }
    parse_channel_json(&out.stdout)
}

/// Returns the channel title and its videos.
pub fn parse_rss(xml: &str) -> Result<(String, Vec<Video>), String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("Invalid feed: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "feed" {
        return Err("Response was not a feed".into());
    }
    fn text<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
        node.children()
            .find(|c| c.is_element() && c.tag_name().name() == name)
            .and_then(|c| c.text())
    }
    let title = text(root, "title").unwrap_or_default().to_string();
    let videos = root
        .children()
        .filter(|n| n.tag_name().name() == "entry")
        .filter_map(|e| {
            let id = text(e, "videoId").filter(|id| is_video_id(id))?.to_string();
            let channel = e
                .children()
                .find(|c| c.tag_name().name() == "author")
                .and_then(|a| text(a, "name"))
                .unwrap_or(&title)
                .to_string();
            Some(Video {
                title: text(e, "title").unwrap_or("(untitled)").to_string(),
                channel,
                channel_id: text(e, "channelId").filter(|c| is_channel_id(c)).map(String::from),
                duration: None,
                view_count: e
                    .descendants()
                    .find(|d| d.tag_name().name() == "statistics")
                    .and_then(|s| s.attribute("views"))
                    .and_then(|v| v.parse().ok()),
                published: text(e, "published")
                    .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
                    .map(|d| d.timestamp()),
                thumbnail: thumbnail(&id),
                id,
                is_live: false,
            })
        })
        .collect();
    Ok((title, videos))
}

pub async fn fetch_rss(http: &reqwest::Client, channel_id: &str) -> Result<(String, Vec<Video>), String> {
    if !is_channel_id(channel_id) {
        return Err(format!("Invalid channel ID: {channel_id}"));
    }
    let url = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
    let body = http
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    parse_rss(&body)
}

/// Used when RSS is down or when loading more than RSS's 15 latest videos.
async fn fetch_with_ytdlp_limit(
    ytdlp: &PathBuf,
    sub: &Subscription,
    limit: usize,
) -> Result<Vec<Video>, String> {
    let url = format!("https://www.youtube.com/channel/{}/videos", sub.channel_id);
    let lim = limit.to_string();
    let out = tools::run(
        ytdlp,
        &[
            "--flat-playlist", "--dump-json", "--no-warnings", "--playlist-end", &lim,
            "--extractor-args", "youtubetab:approximate_date", "--", &url,
        ],
        60,
    )
    .await?;
    let mut videos = parse_flat(&out.stdout);
    if videos.is_empty() && !out.success {
        return Err(out.error_line());
    }
    for v in &mut videos {
        if v.channel.is_empty() {
            v.channel = sub.title.clone();
        }
        v.channel_id = Some(sub.channel_id.clone());
    }
    Ok(videos)
}

async fn fetch_with_ytdlp(ytdlp: &PathBuf, sub: &Subscription) -> Result<Vec<Video>, String> {
    fetch_with_ytdlp_limit(ytdlp, sub, 15).await
}

/// Fetch uploads for a single channel page (prefers yt-dlp for full duration/views + >15 items).
pub async fn fetch_channel_videos(
    http: &reqwest::Client,
    ytdlp: Option<PathBuf>,
    channel_id: &str,
    title: &str,
    limit: usize,
) -> Result<(String, Vec<Video>), String> {
    if !is_channel_id(channel_id) {
        return Err(format!("Invalid channel ID: {channel_id}"));
    }
    let sub = Subscription {
        channel_id: channel_id.to_string(),
        title: title.to_string(),
    };
    if let Some(bin) = ytdlp {
        if let Ok(videos) = fetch_with_ytdlp_limit(&bin, &sub, limit).await {
            let resolved_title = if !title.is_empty() {
                title.to_string()
            } else {
                videos
                    .first()
                    .map(|v| v.channel.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| channel_id.to_string())
            };
            return Ok((resolved_title, videos));
        }
    }
    fetch_rss(http, channel_id).await
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Feed {
    pub videos: Vec<Video>,
    pub errors: Vec<String>,
    pub fallback_count: usize,
}

pub async fn feed(http: &reqwest::Client, ytdlp: Option<PathBuf>, subs: Vec<Subscription>) -> Feed {
    // Phase 1: run all fast RSS requests first so slow yt-dlp fallbacks cannot block healthy channels.
    let rss_results: Vec<_> = stream::iter(subs)
        .map(|sub| async move {
            let res = fetch_rss(http, &sub.channel_id).await;
            (sub, res)
        })
        .buffer_unordered(6)
        .collect()
        .await;

    let mut feed = Feed::default();
    let mut failed = Vec::new();
    for (sub, result) in rss_results {
        match result {
            Ok((_, videos)) => feed.videos.extend(videos),
            Err(err) => failed.push((sub, err)),
        }
    }

    // Phase 2: fall back to yt-dlp for RSS failures, at most two processes at once to limit RAM.
    if let Some(bin) = ytdlp {
        let bin = &bin;
        let fallback_results: Vec<_> = stream::iter(failed)
            .map(|(sub, _)| async move {
                fetch_with_ytdlp(bin, &sub)
                    .await
                    .map_err(|e| format!("{}: {e}", sub.title))
            })
            .buffer_unordered(2)
            .collect()
            .await;

        for result in fallback_results {
            match result {
                Ok(videos) => {
                    feed.videos.extend(videos);
                    feed.fallback_count += 1;
                }
                Err(e) => feed.errors.push(e),
            }
        }
    } else {
        for (sub, rss_error) in failed {
            feed.errors.push(format!("{}: {rss_error}", sub.title));
        }
    }

    sort_newest_first(&mut feed.videos);
    feed.videos.truncate(FEED_LIMIT);
    feed
}

pub fn sort_newest_first(videos: &mut [Video]) {
    videos.sort_by_key(|v| std::cmp::Reverse(v.published.unwrap_or(0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/" xmlns="http://www.w3.org/2005/Atom">
 <title>Chan</title>
 <entry>
  <yt:videoId>dQw4w9WgXcQ</yt:videoId>
  <yt:channelId>UCuAXFkgsw1L7xaCfnd5JJOw</yt:channelId>
  <title>A &amp; B</title>
  <author><name>Chan</name></author>
  <published>2026-01-02T03:04:05+00:00</published>
  <media:group><media:community><media:statistics views="42"/></media:community></media:group>
 </entry>
</feed>"#;

    #[test]
    fn parses_rss() {
        let (title, v) = parse_rss(RSS).unwrap();
        assert_eq!(title, "Chan");
        assert_eq!(v[0].title, "A & B");
        assert_eq!(v[0].view_count, Some(42));
        assert_eq!(v[0].published, Some(1767323045));
        assert!(parse_rss("<html></html>").is_err());
    }

    #[test]
    fn parses_flat_lines_and_skips_non_videos() {
        let out = "noise\n{\"id\":\"dQw4w9WgXcQ\",\"title\":\"T\",\"uploader\":\"U\",\"duration\":61.0}\n{\"id\":\"UCuAXFkgsw1L7xaCfnd5JJOw\"}";
        let v = parse_flat(out);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].channel, "U");
    }

    #[test]
    fn channel_inputs() {
        let id = "UCuAXFkgsw1L7xaCfnd5JJOw";
        for s in [id.to_string(), format!("https://youtube.com/channel/{id}/videos")] {
            assert!(matches!(parse_channel_input(&s), Ok(ChannelInput::Id(_))));
        }
        assert!(matches!(parse_channel_input("@handle"), Ok(ChannelInput::Url(_))));
        assert!(parse_channel_input("https://youtube.com.evil.test/@x").is_err());
        assert!(parse_channel_input("--exec=rm").is_err());
    }

    #[test]
    fn channel_json_falls_back_to_first_entry() {
        let json = r#"{"entries":[{"channel_id":"UCuAXFkgsw1L7xaCfnd5JJOw","uploader":"Chan"}]}"#;
        let sub = parse_channel_json(json).unwrap();
        assert_eq!(sub.channel_id, "UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(sub.title, "Chan");
    }

    #[test]
    fn parses_innertube_search_json() {
        let json = r#"{
          "contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[
            {"itemSectionRenderer":{"contents":[
              {"videoRenderer":{
                "videoId":"dQw4w9WgXcQ",
                "title":{"runs":[{"text":"Test Video"}]},
                "ownerText":{"runs":[{"text":"Test Chan","navigationEndpoint":{"browseEndpoint":{"browseId":"UCuAXFkgsw1L7xaCfnd5JJOw"}}}]},
                "lengthText":{"simpleText":"12:34"},
                "viewCountText":{"simpleText":"12,345 views"},
                "publishedTimeText":{"simpleText":"3 days ago"}
              }}
            ]}},
            {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"abc123"}}}}
          ]}}}}
        }"#;
        let page = parse_innertube_search(json, 1_000_000).unwrap();
        assert_eq!(page.videos.len(), 1);
        let v = &page.videos[0];
        assert_eq!(v.id, "dQw4w9WgXcQ");
        assert_eq!(v.channel, "Test Chan");
        assert_eq!(v.channel_id.as_deref(), Some("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert_eq!(v.duration, Some(754.0));
        assert_eq!(v.view_count, Some(12_345));
        assert_eq!(v.published, Some(1_000_000 - 3 * 86_400));
        assert_eq!(page.continuation.as_deref(), Some("abc123"));
    }

    #[test]
    fn detects_live_stream_in_innertube_and_flat() {
        let json = r#"{
          "contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[
            {"itemSectionRenderer":{"contents":[
              {"videoRenderer":{
                "videoId":"rFZHOHl-L8A",
                "title":{"runs":[{"text":"lofi live"}]},
                "ownerText":{"runs":[{"text":"Lofi Girl"}]},
                "viewCountText":{"runs":[{"text":"5,806"},{"text":" watching"}]},
                "badges":[{"metadataBadgeRenderer":{"style":"BADGE_STYLE_TYPE_LIVE_NOW","label":"LIVE"}}]
              }}
            ]}}
          ]}}}}
        }"#;
        let page = parse_innertube_search(json, 1_000_000).unwrap();
        assert!(page.videos[0].is_live);
        assert_eq!(page.videos[0].view_count, Some(5_806));

        let flat = r#"{"id":"rFZHOHl-L8A","title":"Live","live_status":"is_live"}"#;
        assert!(parse_flat(flat)[0].is_live);
    }
}
