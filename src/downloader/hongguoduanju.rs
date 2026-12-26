use futures::future::join_all;
use tracing::{info, warn};

use crate::error::{AppError, Result};
use crate::models::{PlaylistEntry, VideoMetadata};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HongguoTarget {
    Series {
        series_id: String,
        origin: String,
    },
    Episode {
        series_id: String,
        vid: String,
        origin: String,
    },
    DirectVideo {
        vid: String,
        direct_url: String,
        origin: String,
    },
}

pub fn is_hongguoduanju_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "hongguoduanju.com" || lower.ends_with(".hongguoduanju.com")
}

/// Parses a `hongguoduanju.com` URL into a `HongguoTarget`.
/// Supports:
/// - `https://hongguoduanju.com/player/<series_id>`
/// - `https://hongguoduanju.com/player/<series_id>/<vid>`
/// - `https://hongguoduanju.com/detail?series_id=<series_id>`
/// - `https://hongguoduanju.com/video/public/<vid>/360p.mp4`
pub fn parse_hongguoduanju_url(url: &str) -> Option<HongguoTarget> {
    let trimmed = url.trim();
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "hongguoduanju.com" && !host.ends_with(".hongguoduanju.com") {
        return None;
    }
    let origin = format!("{}://{}", parsed.scheme(), host);
    let segments: Vec<&str> = parsed
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    // 1. Direct public MP4: /video/public/<vid>/<quality>.mp4
    if segments.len() >= 4
        && segments[0].eq_ignore_ascii_case("video")
        && segments[1].eq_ignore_ascii_case("public")
        && segments[3].to_ascii_lowercase().ends_with(".mp4")
    {
        let vid = segments[2].to_string();
        if !vid.is_empty() {
            return Some(HongguoTarget::DirectVideo {
                vid,
                direct_url: trimmed.to_string(),
                origin,
            });
        }
    }

    // 2. Player routes: /player/<series_id> or /player/<series_id>/<vid>
    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("player") {
        let series_id = segments[1].to_string();
        if !series_id.is_empty() && series_id.chars().all(|c| c.is_ascii_digit()) {
            if let Some(vid) = segments.get(2).filter(|s| !s.is_empty()) {
                return Some(HongguoTarget::Episode {
                    series_id,
                    vid: (*vid).to_string(),
                    origin,
                });
            }
            return Some(HongguoTarget::Series { series_id, origin });
        }
    }

    // 3. Query param routes: /detail?series_id=<id>, /home_detail?series_id=<id>, /?series_id=<id>
    let mut series_id_opt = None;
    let mut vid_opt = None;
    for (k, v) in parsed.query_pairs() {
        if k == "series_id" && !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
            series_id_opt = Some(v.into_owned());
        } else if (k == "vid" || k == "item_id") && !v.is_empty() {
            vid_opt = Some(v.into_owned());
        }
    }
    if let Some(series_id) = series_id_opt {
        if let Some(vid) = vid_opt {
            return Some(HongguoTarget::Episode {
                series_id,
                vid,
                origin,
            });
        }
        return Some(HongguoTarget::Series { series_id, origin });
    }

    None
}

fn build_http_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(USER_AGENT);
    if let Some(p) = proxy {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            if let Ok(prx) = reqwest::Proxy::all(trimmed) {
                builder = builder.proxy(prx);
            }
        }
    }
    Ok(builder.build()?)
}

/// Extracts Modern.js `_ROUTER_DATA = {...}` JSON payload from Hongguo SSR HTML.
pub fn extract_router_data(html: &str) -> Option<serde_json::Value> {
    let marker = "_ROUTER_DATA";
    let mut search_from = 0;
    while let Some(pos) = html[search_from..].find(marker) {
        let abs = search_from + pos + marker.len();
        let rest = &html[abs..];
        let trimmed = rest.trim_start();
        if let Some(after_eq) = trimmed.strip_prefix('=') {
            let json_slice = after_eq.trim_start();
            if json_slice.starts_with('{') {
                let mut de = serde_json::Deserializer::from_str(json_slice).into_iter::<serde_json::Value>();
                if let Some(Ok(val)) = de.next() {
                    return Some(val);
                }
            }
        }
        search_from = abs;
    }
    None
}

fn find_loader_with_series_detail(router_data: &serde_json::Value) -> Option<&serde_json::Value> {
    let loader_map = router_data.get("loaderData")?.as_object()?;
    loader_map
        .values()
        .find(|v| v.is_object() && v.get("seriesDetail").is_some())
}

fn public_mp4_url(origin: &str, vid: &str) -> String {
    format!(
        "{}/video/public/{}/360p.mp4",
        origin.trim_end_matches('/'),
        vid
    )
}

/// Probes `{origin}/video/public/{vid}/360p.mp4` via `HEAD` and returns `Some(content_length)` if HTTP 200.
async fn probe_public_mp4(
    client: &reqwest::Client,
    mp4_url: &str,
    referer: &str,
) -> Option<Option<u64>> {
    let resp = client
        .head(mp4_url)
        .header("Referer", referer)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/html") {
        return None;
    }
    let content_len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    Some(content_len)
}

/// Resolves a `hongguoduanju.com` URL into a direct playable `.mp4` stream URL.
pub async fn resolve_hongguoduanju_stream(url: &str, proxy: Option<&str>) -> Result<String> {
    let target = parse_hongguoduanju_url(url)
        .ok_or_else(|| AppError::Generic("Invalid hongguoduanju.com video or drama URL".to_string()))?;

    match target {
        HongguoTarget::DirectVideo { direct_url, .. } => Ok(direct_url),
        HongguoTarget::Episode {
            series_id,
            vid,
            origin,
        } => {
            let client = build_http_client(proxy)?;
            let referer = format!("{}/player/{}/{}", origin, series_id, vid);
            let mp4 = public_mp4_url(&origin, &vid);
            if probe_public_mp4(&client, &mp4, &referer).await.is_some() {
                info!("Hongguoduanju resolved episode stream: {} -> {}", url, mp4);
                return Ok(mp4);
            }
            Err(AppError::Generic(
                "This Hongguo Short Drama episode uses DRM-protected playback and has no public MP4 stream."
                    .to_string(),
            ))
        }
        HongguoTarget::Series { series_id, origin } => {
            let client = build_http_client(proxy)?;
            let page_url = format!("{}/player/{}", origin, series_id);
            let resp = client
                .get(&page_url)
                .header("Referer", format!("{}/", origin))
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err(AppError::Generic(format!(
                    "Hongguoduanju page returned HTTP {}",
                    resp.status()
                )));
            }
            let html = resp.text().await?;
            let router = extract_router_data(&html)
                .ok_or_else(|| AppError::Generic("Failed to parse Hongguoduanju page metadata".to_string()))?;
            let loader = find_loader_with_series_detail(&router)
                .ok_or_else(|| AppError::Generic("Missing series metadata on Hongguoduanju page".to_string()))?;

            let first_vid = loader
                .get("publicVideoSeo")
                .and_then(|s| s.get("itemId"))
                .and_then(|v| v.as_str())
                .or_else(|| {
                    loader
                        .get("seriesDetail")
                        .and_then(|s| s.get("vid_list"))
                        .and_then(|l| l.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                })
                .ok_or_else(|| AppError::Generic("No playable episode found for this Hongguoduanju drama".to_string()))?;

            let mp4 = public_mp4_url(&origin, first_vid);
            if probe_public_mp4(&client, &mp4, &page_url).await.is_some() {
                info!("Hongguoduanju resolved series stream: {} -> {}", url, mp4);
                return Ok(mp4);
            }
            Err(AppError::Generic(
                "No public downloadable MP4 stream found for this Hongguoduanju drama".to_string(),
            ))
        }
    }
}

/// Inspects a `hongguoduanju.com` drama/player/episode page and returns `VideoMetadata`.
pub async fn inspect_hongguoduanju(url: &str, proxy: Option<&str>) -> Result<VideoMetadata> {
    let target = parse_hongguoduanju_url(url)
        .ok_or_else(|| AppError::Generic("Invalid hongguoduanju.com video or drama URL".to_string()))?;

    let client = build_http_client(proxy)?;

    if let HongguoTarget::DirectVideo {
        vid,
        direct_url,
        origin,
    } = target
    {
        let referer = format!("{}/", origin);
        let content_length = probe_public_mp4(&client, &direct_url, &referer)
            .await
            .ok_or_else(|| AppError::Generic("Hongguoduanju video URL returned HTTP 404".to_string()))?;
        return Ok(VideoMetadata {
            url: direct_url,
            title: format!("Hongguo Drama {}", vid),
            content_length,
            content_type: Some("video/mp4".to_string()),
            supports_ranges: true,
            is_extractor: false,
            duration_seconds: None,
            resolution: Some("360p".to_string()),
            ext: Some("mp4".to_string()),
            is_playlist: false,
            playlist_count: 0,
            playlist_entries: Vec::new(),
            has_subtitles: false,
            subtitles_summary: "No subtitles".to_string(),
            thumbnail_url: None,
            fps: Some(30.0),
            vcodec: Some("H.264".to_string()),
            acodec: Some("AAC".to_string()),
            size_best: content_length,
            size_1080p: None,
            size_720p: None,
            size_480p: None,
            size_audio: None,
            referer: Some(referer),
            available_formats: Vec::new(),
        });
    }

    let (series_id, requested_vid, origin) = match target {
        HongguoTarget::Series { series_id, origin } => (series_id, None, origin),
        HongguoTarget::Episode {
            series_id,
            vid,
            origin,
        } => (series_id, Some(vid), origin),
        HongguoTarget::DirectVideo { .. } => unreachable!(),
    };

    let page_url = match &requested_vid {
        Some(vid) => format!("{}/player/{}/{}", origin, series_id, vid),
        None => format!("{}/player/{}", origin, series_id),
    };

    let resp = client
        .get(&page_url)
        .header("Referer", format!("{}/", origin))
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(AppError::Generic(format!(
            "Hongguoduanju page returned HTTP {}",
            resp.status()
        )));
    }

    let html = resp.text().await?;
    let router = extract_router_data(&html)
        .ok_or_else(|| AppError::Generic("Failed to parse Hongguoduanju SSR metadata".to_string()))?;
    let loader = find_loader_with_series_detail(&router)
        .ok_or_else(|| AppError::Generic("Missing seriesDetail in Hongguoduanju page".to_string()))?;

    let series_detail = loader.get("seriesDetail");
    let series_name = series_detail
        .and_then(|s| s.get("series_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Hongguo Drama {}", series_id));

    let thumbnail_url = series_detail
        .and_then(|s| s.get("series_cover"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            loader
                .get("publicVideoSeo")
                .and_then(|s| s.get("posterUrl"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("http"));

    let mut vid_list: Vec<String> = series_detail
        .and_then(|s| s.get("vid_list"))
        .and_then(|l| l.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Fallback: include publicVideoSeo.itemId if vid_list was empty
    if vid_list.is_empty() {
        if let Some(seo_vid) = loader
            .get("publicVideoSeo")
            .and_then(|s| s.get("itemId"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            vid_list.push(seo_vid.to_string());
        }
    }

    let seo_duration = loader
        .get("publicVideoSeo")
        .and_then(|s| s.get("durationSeconds"))
        .and_then(|v| v.as_f64())
        .map(|d| d.round() as u64);

    let seo_resolution = match (
        loader
            .get("publicVideoSeo")
            .and_then(|s| s.get("width"))
            .and_then(|v| v.as_u64()),
        loader
            .get("publicVideoSeo")
            .and_then(|s| s.get("height"))
            .and_then(|v| v.as_u64()),
    ) {
        (Some(w), Some(h)) if w > 0 && h > 0 => format!("{}x{} (360p)", w, h),
        _ => "360p".to_string(),
    };

    // Map episode durations from episodeSummaries when available
    let find_ep_duration = |target_vid: &str, ep_no: usize| -> Option<u64> {
        loader
            .get("episodeSummaries")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find(|e| {
                    e.get("item_id").and_then(|v| v.as_str()) == Some(target_vid)
                        || e.get("episode_no").and_then(|v| v.as_u64()) == Some(ep_no as u64)
                })
            })
            .and_then(|e| e.get("duration_seconds"))
            .and_then(|v| v.as_u64())
    };

    // Single specific episode requested: /player/<series_id>/<vid>
    if let Some(vid) = requested_vid {
        let ep_no = vid_list
            .iter()
            .position(|v| v == &vid)
            .map(|i| i + 1)
            .unwrap_or(1);
        let mp4_url = public_mp4_url(&origin, &vid);
        let content_length = probe_public_mp4(&client, &mp4_url, &page_url)
            .await
            .ok_or_else(|| {
                AppError::Generic(format!(
                    "Episode {} of \"{}\" uses DRM-protected playback and has no public MP4 stream.",
                    ep_no, series_name
                ))
            })?;

        let duration_seconds = find_ep_duration(&vid, ep_no).or(seo_duration);
        return Ok(VideoMetadata {
            url: mp4_url,
            title: format!("{} - EP {:02}", series_name, ep_no),
            content_length,
            content_type: Some("video/mp4".to_string()),
            supports_ranges: true,
            is_extractor: false,
            duration_seconds,
            resolution: Some(seo_resolution),
            ext: Some("mp4".to_string()),
            is_playlist: false,
            playlist_count: 0,
            playlist_entries: Vec::new(),
            has_subtitles: false,
            subtitles_summary: "No subtitles".to_string(),
            thumbnail_url,
            fps: Some(30.0),
            vcodec: Some("H.264".to_string()),
            acodec: Some("AAC".to_string()),
            size_best: content_length,
            size_1080p: None,
            size_720p: None,
            size_480p: None,
            size_audio: None,
            referer: Some(page_url),
            available_formats: Vec::new(),
        });
    }

    // Series URL: probe all candidate vids in parallel to include only publicly downloadable MP4 episodes
    let probe_futures = vid_list.iter().enumerate().map(|(idx, vid)| {
        let client = &client;
        let origin = &origin;
        let series_id = &series_id;
        async move {
            let ep_no = idx + 1;
            let ep_referer = if ep_no == 1 {
                format!("{}/player/{}", origin, series_id)
            } else {
                format!("{}/player/{}/{}", origin, series_id, vid)
            };
            let mp4 = public_mp4_url(origin, vid);
            let len_opt = probe_public_mp4(client, &mp4, &ep_referer).await?;
            Some((ep_no, vid.clone(), mp4, ep_referer, len_opt))
        }
    });

    let available: Vec<(usize, String, String, String, Option<u64>)> = join_all(probe_futures)
        .await
        .into_iter()
        .flatten()
        .collect();

    if available.is_empty() {
        warn!(
            "Hongguoduanju drama {} ({}) has no public MP4 episodes available",
            series_id, series_name
        );
        return Err(AppError::Generic(format!(
            "No public downloadable MP4 episodes found for \"{}\" (all episodes require DRM playback).",
            series_name
        )));
    }

    let (first_ep_no, first_vid, first_mp4, first_referer, first_len) = available[0].clone();
    let is_playlist = available.len() > 1;
    let playlist_entries: Vec<PlaylistEntry> = if is_playlist {
        available
            .iter()
            .map(|(ep_no, _vid, mp4, ep_ref, _len)| PlaylistEntry {
                title: format!("{} - EP {:02}", series_name, ep_no),
                url: mp4.clone(),
                referer: Some(ep_ref.clone()),
            })
            .collect()
    } else {
        Vec::new()
    };

    let duration_seconds = find_ep_duration(&first_vid, first_ep_no).or(seo_duration);
    info!(
        "Hongguoduanju inspected \"{}\" ({}): {} downloadable episode(s)",
        series_name,
        series_id,
        available.len()
    );

    Ok(VideoMetadata {
        url: first_mp4,
        title: if is_playlist {
            series_name
        } else {
            format!("{} - EP {:02}", series_name, first_ep_no)
        },
        content_length: if is_playlist { None } else { first_len },
        content_type: Some("video/mp4".to_string()),
        supports_ranges: true,
        is_extractor: false,
        duration_seconds,
        resolution: Some(seo_resolution),
        ext: Some("mp4".to_string()),
        is_playlist,
        playlist_count: playlist_entries.len(),
        playlist_entries,
        has_subtitles: false,
        subtitles_summary: "No subtitles".to_string(),
        thumbnail_url,
        fps: Some(30.0),
        vcodec: Some("H.264".to_string()),
        acodec: Some("AAC".to_string()),
        size_best: first_len,
        size_1080p: None,
        size_720p: None,
        size_480p: None,
        size_audio: None,
        referer: Some(first_referer),
        available_formats: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hongguoduanju_url() {
        assert!(is_hongguoduanju_url("https://hongguoduanju.com/detail?series_id=7709066952097926168"));
        assert!(is_hongguoduanju_url("https://www.hongguoduanju.com/player/7709066952097926168"));
        assert!(!is_hongguoduanju_url("https://example.com/detail?series_id=7709066952097926168"));

        assert_eq!(
            parse_hongguoduanju_url("https://hongguoduanju.com/detail?series_id=7709066952097926168"),
            Some(HongguoTarget::Series {
                series_id: "7709066952097926168".to_string(),
                origin: "https://hongguoduanju.com".to_string(),
            })
        );
        assert_eq!(
            parse_hongguoduanju_url("https://hongguoduanju.com/player/7709066952097926168"),
            Some(HongguoTarget::Series {
                series_id: "7709066952097926168".to_string(),
                origin: "https://hongguoduanju.com".to_string(),
            })
        );
        assert_eq!(
            parse_hongguoduanju_url(
                "https://hongguoduanju.com/player/7709066952097926168/v1_CHdZmoWXkeJ8IgzW-3fr2ml-SsA"
            ),
            Some(HongguoTarget::Episode {
                series_id: "7709066952097926168".to_string(),
                vid: "v1_CHdZmoWXkeJ8IgzW-3fr2ml-SsA".to_string(),
                origin: "https://hongguoduanju.com".to_string(),
            })
        );
        assert_eq!(
            parse_hongguoduanju_url(
                "https://hongguoduanju.com/video/public/v1_zMNhVI1W_-oTPTt3VIjKHbsJkgc/360p.mp4"
            ),
            Some(HongguoTarget::DirectVideo {
                vid: "v1_zMNhVI1W_-oTPTt3VIjKHbsJkgc".to_string(),
                direct_url:
                    "https://hongguoduanju.com/video/public/v1_zMNhVI1W_-oTPTt3VIjKHbsJkgc/360p.mp4"
                        .to_string(),
                origin: "https://hongguoduanju.com".to_string(),
            })
        );
        assert_eq!(parse_hongguoduanju_url("https://hongguoduanju.com/"), None);
    }

    #[test]
    fn test_extract_router_data() {
        let html = r#"<script>_ROUTER_DATA = {"loaderData":{"player_(series_id)/page":{"seriesDetail":{"series_name":"测试短剧","vid_list":["v1_abc"]}}}};window.__extra=1;</script>"#;
        let data = extract_router_data(html).expect("should parse _ROUTER_DATA");
        let loader = find_loader_with_series_detail(&data).expect("should find seriesDetail loader");
        assert_eq!(loader["seriesDetail"]["series_name"], "测试短剧");
    }

    #[tokio::test]
    #[ignore]
    async fn test_inspect_hongguoduanju_live() {
        let meta = inspect_hongguoduanju(
            "https://hongguoduanju.com/detail?series_id=7709066952097926168",
            None,
        )
        .await
        .expect("should inspect hongguoduanju detail url");
        assert!(meta.url.contains("/video/public/"));
        assert!(meta.url.ends_with(".mp4"));
        assert!(meta.is_playlist);
        assert!(meta.playlist_count >= 1);
        println!(
            "HONGGUO SERIES: title={:?}, eps={}, first_url={}",
            meta.title, meta.playlist_count, meta.url
        );

        let ep_meta = inspect_hongguoduanju(
            "https://hongguoduanju.com/player/7709066952097926168/v1_CHdZmoWXkeJ8IgzW-3fr2ml-SsA",
            None,
        )
        .await
        .expect("should inspect specific hongguoduanju episode");
        assert!(!ep_meta.is_playlist);
        assert!(ep_meta.url.contains("v1_CHdZmoWXkeJ8IgzW-3fr2ml-SsA/360p.mp4"));
        assert!(ep_meta.content_length.unwrap_or(0) > 100_000);
        println!(
            "HONGGUO EP2: title={:?}, len={:?}, url={}",
            ep_meta.title, ep_meta.content_length, ep_meta.url
        );
    }
}
