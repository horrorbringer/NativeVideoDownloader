use std::collections::HashSet;

use serde_json::Value;
use tracing::{info, warn};

use crate::error::{AppError, Result};
use crate::models::{PlaylistEntry, StreamFormatInfo, VideoMetadata};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinterestTarget {
    Pin(String),
    Board { user: String, slug: String },
    Unknown,
}

pub fn is_pinterest_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("pinterest.") || lower.contains("pin.it/")
}

/// Parses a canonical Pinterest URL into a `Pin`, `Board`, or `Unknown` target.
pub fn parse_pinterest_target(url: &str) -> PinterestTarget {
    let trimmed = url.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return PinterestTarget::Unknown;
    };
    let after_scheme = &trimmed[scheme_end + 3..];
    let Some(path_start) = after_scheme.find('/') else {
        return PinterestTarget::Unknown;
    };
    let host = after_scheme[..path_start].to_ascii_lowercase();
    if !host.contains("pinterest.") {
        return PinterestTarget::Unknown;
    }

    let path_and_query = &after_scheme[path_start..];
    let path = path_and_query
        .split(&['?', '#'][..])
        .next()
        .unwrap_or(path_and_query);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if segments.is_empty() {
        return PinterestTarget::Unknown;
    }

    // /pin/123456789/ or /pin/some-slug--123456789/
    if segments[0].eq_ignore_ascii_case("pin") {
        if let Some(raw_id) = segments.get(1) {
            let pin_id = raw_id
                .rsplit("--")
                .next()
                .unwrap_or(raw_id)
                .trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if !pin_id.is_empty() {
                return PinterestTarget::Pin(pin_id.to_string());
            }
        }
        return PinterestTarget::Unknown;
    }

    // Reserved top-level routes that are not user boards
    let reserved = [
        "search", "ideas", "today", "settings", "login", "signup", "business",
        "about", "explore", "categories", "topics", "_", "resource",
    ];
    let first_lower = segments[0].to_ascii_lowercase();
    if reserved.contains(&first_lower.as_str()) {
        return PinterestTarget::Unknown;
    }

    if segments.len() >= 2 && !segments[1].is_empty() && !segments[1].starts_with('_') {
        return PinterestTarget::Board {
            user: segments[0].to_string(),
            slug: segments[1].to_string(),
        };
    }

    PinterestTarget::Unknown
}

fn build_client(proxy: Option<&str>) -> Result<reqwest::Client> {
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

/// Resolves `pin.it` short URLs to their canonical `pinterest.com` destination.
async fn resolve_canonical_url(client: &reqwest::Client, url: &str) -> String {
    if !url.to_ascii_lowercase().contains("pin.it") {
        return url.to_string();
    }
    match client.get(url).send().await {
        Ok(resp) => resp.url().to_string(),
        Err(_) => url.to_string(),
    }
}

/// Extracts `<script id="__PWS_DATA__" type="application/json">...</script>` from HTML.
pub fn extract_pws_data(html: &str) -> Option<Value> {
    for marker in ["id=\"__PWS_DATA__\"", "id='__PWS_DATA__'"] {
        if let Some(pos) = html.find(marker) {
            let after = &html[pos..];
            if let Some(gt) = after.find('>') {
                let json_start = &after[gt + 1..];
                if let Some(end) = json_start.find("</script>") {
                    let raw = json_start[..end].trim();
                    if let Ok(val) = serde_json::from_str::<Value>(raw) {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn extract_meta_content(html: &str, attr_key: &str, attr_val: &str) -> Option<String> {
    let needle_dq = format!("{}=\"{}\"", attr_key, attr_val);
    let needle_sq = format!("{}='{}'", attr_key, attr_val);
    let pos = html.find(&needle_dq).or_else(|| html.find(&needle_sq))?;
    let tag_start = html[..pos].rfind('<')?;
    let tag_end = html[pos..].find('>')? + pos;
    let tag = &html[tag_start..=tag_end];
    for c_needle in ["content=\"", "content='"] {
        if let Some(c_pos) = tag.find(c_needle) {
            let quote = c_needle.chars().last().unwrap();
            let rest = &tag[c_pos + c_needle.len()..];
            if let Some(end) = rest.find(quote) {
                let val = rest[..end].trim();
                if !val.is_empty() {
                    return Some(val.replace("&amp;", "&"));
                }
            }
        }
    }
    None
}

fn clean_pin_title(raw: &str, fallback: &str) -> String {
    let single_line: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = single_line.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    if trimmed.chars().count() > 80 {
        let truncated: String = trimmed.chars().take(77).collect();
        format!("{}...", truncated.trim_end())
    } else {
        trimmed.to_string()
    }
}

fn infer_ext_from_url(url: &str, default_ext: &str) -> String {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    for ext in ["mp4", "m3u8", "gif", "png", "webp", "jpg", "jpeg"] {
        if path.ends_with(&format!(".{}", ext)) {
            return if ext == "jpeg" { "jpg".to_string() } else { ext.to_string() };
        }
    }
    default_ext.to_string()
}

/// Recursively searches `__PWS_DATA__` for a pin object matching `pin_id` (or any object with `videos` / `images.orig`).
fn find_pin_object<'a>(val: &'a Value, pin_id: &str) -> Option<&'a Value> {
    if let Some(obj) = val.as_object() {
        // Direct match in pins map: pins[pin_id]
        if let Some(pins_map) = obj.get("pins").and_then(|v| v.as_object()) {
            if let Some(pin) = pins_map.get(pin_id) {
                return Some(pin);
            }
        }
        // Object itself has matching id and media fields
        let id_matches = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(|id| id == pin_id)
            .unwrap_or(false);
        if id_matches && (obj.contains_key("videos") || obj.contains_key("images") || obj.contains_key("story_pin_data")) {
            return Some(val);
        }
        for v in obj.values() {
            if let Some(found) = find_pin_object(v, pin_id) {
                return Some(found);
            }
        }
    } else if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(found) = find_pin_object(item, pin_id) {
                return Some(found);
            }
        }
    }
    None
}

/// Extracts `(best_url, ext, resolution, available_formats)` from a Pinterest `videos.video_list` object.
fn extract_video_from_pin(pin: &Value) -> Option<(String, String, Option<String>, Vec<StreamFormatInfo>)> {
    let video_list = pin.get("videos")?.get("video_list")?.as_object()?;
    let mut mp4_candidates: Vec<(u64, String, u64, u64)> = Vec::new();
    let mut hls_fallback: Option<(String, u64, u64)> = None;

    for (_key, item) in video_list {
        let Some(url) = item.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let w = item.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let h = item.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
        let lower = url.to_ascii_lowercase();
        if lower.contains(".mp4") {
            mp4_candidates.push((h * 10000 + w, url.to_string(), w, h));
        } else if lower.contains(".m3u8") && hls_fallback.is_none() {
            hls_fallback = Some((url.to_string(), w, h));
        }
    }

    mp4_candidates.sort_by(|a, b| b.0.cmp(&a.0));

    if let Some((_, best_url, bw, bh)) = mp4_candidates.first() {
        let res = if *bh > 0 { Some(format!("{}p", bh)) } else { None };
        let mut formats = Vec::new();
        for (_, u, w, h) in &mp4_candidates {
            if *h > 0 {
                let fid = format!("{}p", h);
                if !formats.iter().any(|f: &StreamFormatInfo| f.format_id == fid) {
                    formats.push(StreamFormatInfo {
                        format_id: fid.clone(),
                        quality_label: format!("{}p MP4", h),
                        resolution: format!("{}x{}", w, h),
                        fps_text: "".to_string(),
                        video_codec: "H.264".to_string(),
                        audio_codec: "AAC".to_string(),
                        container: "MP4".to_string(),
                        size_text: "".to_string(),
                        is_video: true,
                        is_recommended: *h == *bh,
                    });
                }
            } else if formats.is_empty() {
                let _ = u;
            }
        }
        let _ = bw;
        return Some((best_url.clone(), "mp4".to_string(), res, formats));
    }

    if let Some((hls_url, _w, h)) = hls_fallback {
        let res = if h > 0 { Some(format!("{}p (HLS)", h)) } else { Some("HLS".to_string()) };
        return Some((hls_url, "mp4".to_string(), res, Vec::new()));
    }

    None
}

fn extract_best_image_from_pin(pin: &Value) -> Option<(String, String, Option<String>)> {
    let images = pin.get("images")?.as_object()?;
    for key in ["orig", "originals", "736x", "564x", "474x"] {
        if let Some(img) = images.get(key) {
            if let Some(url) = img.get("url").and_then(|v| v.as_str()) {
                let w = img.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                let h = img.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                let res = if w > 0 && h > 0 {
                    Some(format!("{}x{}", w, h))
                } else {
                    None
                };
                let ext = infer_ext_from_url(url, "jpg");
                return Some((url.to_string(), ext, res));
            }
        }
    }
    None
}

/// Extracts slides from a multi-page Idea Pin / Carousel (`story_pin_data.pages`).
fn extract_story_slides(pin: &Value, base_title: &str, referer: &str) -> Vec<PlaylistEntry> {
    let mut entries = Vec::new();
    let Some(pages) = pin
        .get("story_pin_data")
        .and_then(|s| s.get("pages"))
        .and_then(|p| p.as_array())
    else {
        return entries;
    };

    for (idx, page) in pages.iter().enumerate() {
        let mut slide_url: Option<String> = None;
        if let Some(blocks) = page.get("blocks").and_then(|b| b.as_array()) {
            for block in blocks {
                if let Some((v_url, _, _, _)) = block.get("video").and_then(|v| {
                    let wrapped = serde_json::json!({ "videos": v });
                    extract_video_from_pin(&wrapped)
                }) {
                    slide_url = Some(v_url);
                    break;
                }
                if let Some(i_url) = block
                    .get("image")
                    .and_then(|img| img.get("images"))
                    .and_then(|imgs| {
                        let wrapped = serde_json::json!({ "images": imgs });
                        extract_best_image_from_pin(&wrapped).map(|(u, _, _)| u)
                    })
                {
                    slide_url = Some(i_url);
                    break;
                }
            }
        }
        if let Some(u) = slide_url {
            entries.push(PlaylistEntry {
                title: format!("{} - Slide {:02}", base_title, idx + 1),
                url: u,
                referer: Some(referer.to_string()),
            });
        }
    }

    entries
}

/// Collects pin entries from a Pinterest board's `__PWS_DATA__` or HTML links.
fn collect_board_entries(pws: Option<&Value>, html: &str, origin_url: &str) -> (Option<String>, Vec<PlaylistEntry>) {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut board_name: Option<String> = None;

    if let Some(root) = pws {
        // Find board name
        fn find_board_name(val: &Value) -> Option<String> {
            if let Some(obj) = val.as_object() {
                if let Some(boards) = obj.get("boards").and_then(|b| b.as_object()) {
                    for b in boards.values() {
                        if let Some(n) = b.get("name").and_then(|v| v.as_str()) {
                            if !n.trim().is_empty() {
                                return Some(n.trim().to_string());
                            }
                        }
                    }
                }
                for v in obj.values() {
                    if let Some(found) = find_board_name(v) {
                        return Some(found);
                    }
                }
            } else if let Some(arr) = val.as_array() {
                for item in arr {
                    if let Some(found) = find_board_name(item) {
                        return Some(found);
                    }
                }
            }
            None
        }
        board_name = find_board_name(root);

        // Collect pins from `pins` map
        fn collect_pins_from_map(val: &Value, seen: &mut HashSet<String>, entries: &mut Vec<PlaylistEntry>, origin_url: &str) {
            if let Some(obj) = val.as_object() {
                if let Some(pins_map) = obj.get("pins").and_then(|v| v.as_object()) {
                    for (pin_id, pin) in pins_map {
                        if !pin_id.chars().all(|c| c.is_ascii_digit()) || seen.contains(pin_id) {
                            continue;
                        }
                        let media_url = extract_video_from_pin(pin)
                            .map(|(u, _, _, _)| u)
                            .or_else(|| extract_best_image_from_pin(pin).map(|(u, _, _)| u))
                            .unwrap_or_else(|| format!("https://www.pinterest.com/pin/{}/", pin_id));

                        let raw_title = pin
                            .get("grid_title")
                            .or_else(|| pin.get("title"))
                            .or_else(|| pin.get("description"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let title = clean_pin_title(raw_title, &format!("Pin {}", pin_id));
                        seen.insert(pin_id.clone());
                        entries.push(PlaylistEntry {
                            title,
                            url: media_url,
                            referer: Some(origin_url.to_string()),
                        });
                    }
                }
                for v in obj.values() {
                    collect_pins_from_map(v, seen, entries, origin_url);
                }
            } else if let Some(arr) = val.as_array() {
                for item in arr {
                    collect_pins_from_map(item, seen, entries, origin_url);
                }
            }
        }
        collect_pins_from_map(root, &mut seen, &mut entries, origin_url);
    }

    // Fallback: scan HTML for `/pin/<digits>/` links if `__PWS_DATA__` yielded nothing
    if entries.is_empty() {
        let mut cursor = 0;
        while let Some(pos) = html[cursor..].find("/pin/") {
            let start = cursor + pos + 5;
            let digits: String = html[start..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if digits.len() >= 6 && !seen.contains(&digits) {
                seen.insert(digits.clone());
                entries.push(PlaylistEntry {
                    title: format!("Pin {}", digits),
                    url: format!("https://www.pinterest.com/pin/{}/", digits),
                    referer: Some(origin_url.to_string()),
                });
            }
            cursor = start;
        }
    }

    (board_name, entries)
}

/// Inspects a Pinterest Pin, Idea Pin, or Board URL and returns `VideoMetadata`.
pub async fn inspect_pinterest(url: &str, proxy: Option<&str>) -> Result<VideoMetadata> {
    let client = build_client(proxy)?;
    let canonical_url = resolve_canonical_url(&client, url).await;
    let target = parse_pinterest_target(&canonical_url);

    let resp = client
        .get(&canonical_url)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(AppError::Generic(format!(
            "Pinterest returned HTTP {}",
            resp.status()
        )));
    }

    let final_url = resp.url().to_string();
    let html = resp.text().await?;
    let pws = extract_pws_data(&html);

    match target {
        PinterestTarget::Board { user, slug } => {
            let (board_name_opt, entries) = collect_board_entries(pws.as_ref(), &html, &final_url);
            if entries.is_empty() {
                return Err(AppError::Generic(
                    "No pins found on this Pinterest board (it may be private or require login)".to_string(),
                ));
            }
            let board_title = board_name_opt
                .or_else(|| extract_meta_content(&html, "property", "og:title"))
                .unwrap_or_else(|| format!("{} - {}", user, slug.replace('-', " ")));
            let thumb = extract_meta_content(&html, "property", "og:image");
            let count = entries.len();
            info!("Pinterest board '{}' extracted {} pins", board_title, count);

            Ok(VideoMetadata {
                url: entries[0].url.clone(),
                title: board_title,
                content_length: None,
                content_type: Some("video/mp4".to_string()),
                supports_ranges: true,
                is_extractor: false,
                duration_seconds: None,
                resolution: Some(format!("{} Pins Board", count)),
                ext: Some("mp4".to_string()),
                is_playlist: true,
                playlist_count: count,
                playlist_entries: entries,
                has_subtitles: false,
                subtitles_summary: "No subtitles".to_string(),
                thumbnail_url: thumb,
                referer: Some("https://www.pinterest.com/".to_string()),
                ..Default::default()
            })
        }
        PinterestTarget::Pin(pin_id) => {
            let pin_obj = pws.as_ref().and_then(|root| find_pin_object(root, &pin_id));

            let og_title = extract_meta_content(&html, "property", "og:title");
            let og_image = extract_meta_content(&html, "property", "og:image");
            let og_video = extract_meta_content(&html, "property", "og:video")
                .or_else(|| extract_meta_content(&html, "property", "og:video:secure_url"));

            let raw_title = pin_obj
                .and_then(|p| {
                    p.get("grid_title")
                        .or_else(|| p.get("title"))
                        .or_else(|| p.get("seo_title"))
                        .or_else(|| p.get("description"))
                        .and_then(|v| v.as_str())
                })
                .or(og_title.as_deref())
                .unwrap_or("");
            let title = clean_pin_title(raw_title, &format!("Pinterest Pin {}", pin_id));

            // 1. Check multi-slide Idea Pin / Carousel
            if let Some(pin) = pin_obj {
                let slides = extract_story_slides(pin, &title, &final_url);
                if slides.len() > 1 {
                    let count = slides.len();
                    let thumb = extract_best_image_from_pin(pin)
                        .map(|(u, _, _)| u)
                        .or(og_image);
                    info!("Pinterest Idea Pin '{}' extracted {} slides", title, count);
                    return Ok(VideoMetadata {
                        url: slides[0].url.clone(),
                        title,
                        content_type: Some("video/mp4".to_string()),
                        supports_ranges: true,
                        is_extractor: false,
                        resolution: Some(format!("{} Slides", count)),
                        ext: Some("mp4".to_string()),
                        is_playlist: true,
                        playlist_count: count,
                        playlist_entries: slides,
                        thumbnail_url: thumb,
                        referer: Some("https://www.pinterest.com/".to_string()),
                        ..Default::default()
                    });
                }
            }

            // 2. Check Video Pin (PWS video_list or og:video)
            if let Some((v_url, ext, res, formats)) = pin_obj
                .and_then(extract_video_from_pin)
                .or_else(|| og_video.map(|u| (u, "mp4".to_string(), Some("Video".to_string()), Vec::new())))
            {
                let is_hls = v_url.to_ascii_lowercase().contains(".m3u8");
                let thumb = pin_obj
                    .and_then(extract_best_image_from_pin)
                    .map(|(u, _, _)| u)
                    .or(og_image);
                info!("Pinterest video pin '{}' resolved: {}", title, v_url);
                return Ok(VideoMetadata {
                    url: v_url,
                    title,
                    content_type: Some(if is_hls {
                        "application/vnd.apple.mpegurl".to_string()
                    } else {
                        "video/mp4".to_string()
                    }),
                    supports_ranges: true,
                    is_extractor: is_hls,
                    resolution: res,
                    ext: Some(ext),
                    thumbnail_url: thumb,
                    vcodec: Some("H.264".to_string()),
                    acodec: Some("AAC".to_string()),
                    referer: Some("https://www.pinterest.com/".to_string()),
                    available_formats: formats,
                    ..Default::default()
                });
            }

            // 3. Check Image / GIF Pin (PWS images.orig or og:image)
            if let Some((img_url, ext, res)) = pin_obj
                .and_then(extract_best_image_from_pin)
                .or_else(|| og_image.clone().map(|u| (u.clone(), infer_ext_from_url(&u, "jpg"), None)))
            {
                let mime = match ext.as_str() {
                    "png" => "image/png",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    _ => "image/jpeg",
                };
                info!("Pinterest image/GIF pin '{}' resolved ({}): {}", title, ext, img_url);
                return Ok(VideoMetadata {
                    url: img_url.clone(),
                    title,
                    content_type: Some(mime.to_string()),
                    supports_ranges: true,
                    is_extractor: false,
                    resolution: res.or_else(|| Some(ext.to_uppercase())),
                    ext: Some(ext),
                    thumbnail_url: Some(img_url),
                    referer: Some("https://www.pinterest.com/".to_string()),
                    ..Default::default()
                });
            }

            Err(AppError::Generic(
                "Could not extract media stream or image from Pinterest pin".to_string(),
            ))
        }
        PinterestTarget::Unknown => {
            warn!("Unrecognized Pinterest URL structure: {}", canonical_url);
            Err(AppError::Generic(
                "Unsupported Pinterest URL format (expected a Pin or Board URL)".to_string(),
            ))
        }
    }
}

/// Resolves a Pinterest pin URL to its direct media URL (for queued board items).
pub async fn resolve_pinterest_stream(url: &str, proxy: Option<&str>) -> Result<String> {
    let meta = inspect_pinterest(url, proxy).await?;
    Ok(meta.url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pinterest_target() {
        assert_eq!(
            parse_pinterest_target("https://www.pinterest.com/pin/1234567890/"),
            PinterestTarget::Pin("1234567890".to_string())
        );
        assert_eq!(
            parse_pinterest_target("https://www.pinterest.com/pin/cool-anime-art--987654321/"),
            PinterestTarget::Pin("987654321".to_string())
        );
        assert_eq!(
            parse_pinterest_target("https://www.pinterest.com/vannydev/cyberpunk-art/"),
            PinterestTarget::Board {
                user: "vannydev".to_string(),
                slug: "cyberpunk-art".to_string()
            }
        );
        assert_eq!(
            parse_pinterest_target("https://www.pinterest.com/search/pins/?q=anime"),
            PinterestTarget::Unknown
        );
    }

    #[test]
    fn test_extract_pin_from_pws_data() {
        let html = r#"<html><head><script id="__PWS_DATA__" type="application/json">{"props":{"initialReduxState":{"pins":{"12345":{"id":"12345","grid_title":"Cyberpunk Loop","videos":{"video_list":{"V_720P":{"url":"https://v1.pinimg.com/videos/mc/720p/ab/cd/ef.mp4","width":720,"height":1280},"V_480P":{"url":"https://v1.pinimg.com/videos/mc/480p/ab/cd/ef.mp4","width":480,"height":854}}},"images":{"orig":{"url":"https://i.pinimg.com/originals/ab/cd/ef.jpg","width":720,"height":1280}}}}}}}</script></head></html>"#;
        let pws = extract_pws_data(html).expect("should parse __PWS_DATA__");
        let pin = find_pin_object(&pws, "12345").expect("should find pin");
        let (v_url, ext, res, formats) = extract_video_from_pin(pin).expect("should extract video");
        assert_eq!(v_url, "https://v1.pinimg.com/videos/mc/720p/ab/cd/ef.mp4");
        assert_eq!(ext, "mp4");
        assert_eq!(res, Some("1280p".to_string()));
        assert_eq!(formats.len(), 2);
    }
}
