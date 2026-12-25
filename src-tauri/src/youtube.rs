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
            Some(Video {
                title: text("title").unwrap_or_else(|| "(untitled)".into()),
                channel: text("channel").or_else(|| text("uploader")).unwrap_or_default(),
                channel_id: text("channel_id").filter(|c| is_channel_id(c)),
                duration: v.get("duration").and_then(Value::as_f64),
                view_count: v.get("view_count").and_then(Value::as_u64),
                published: v.get("timestamp").and_then(Value::as_i64),
                thumbnail: thumbnail(&id),
                id,
            })
        })
        .collect()
}

pub async fn search(ytdlp: &PathBuf, query: &str) -> Result<Vec<Video>, String> {
    let target = format!("ytsearch20:{query}");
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

/// Used when RSS is down. Dates are approximate.
async fn fetch_with_ytdlp(ytdlp: &PathBuf, sub: &Subscription) -> Result<Vec<Video>, String> {
    let url = format!("https://www.youtube.com/channel/{}/videos", sub.channel_id);
    let out = tools::run(
        ytdlp,
        &[
            "--flat-playlist", "--dump-json", "--no-warnings", "--playlist-end", "15",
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
}
