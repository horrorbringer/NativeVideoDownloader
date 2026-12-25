use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use hkdf::Hkdf;
use p256::{ecdh::EphemeralSecret, EncodedPoint, PublicKey};
use rand_core::OsRng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tracing::{info, warn};

use crate::error::{AppError, Result};
use crate::models::{PlaylistEntry, VideoMetadata};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Decrypts AES-128-CBC encrypted thumbnail images from `pic.qnlycc.cn` using the public
/// `CryptoImageProtocol` key/IV. Returns `None` if decryption or padding fails.
pub fn decrypt_huangguoai_image(encrypted: &[u8]) -> Option<Vec<u8>> {
    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
    if encrypted.is_empty() || encrypted.len() % 16 != 0 {
        return None;
    }
    let key = b"f5d965df75336270";
    let iv = b"97b60394abc2fbe1";
    let mut buf = encrypted.to_vec();
    let decrypted = Aes128CbcDec::new_from_slices(key, iv)
        .ok()?
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .ok()?;
    Some(decrypted.to_vec())
}

pub fn is_huangguoai_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("huangguoai.com/")
}

/// Parses a huangguoai.com video URL into `(video_id, optional_episode_number, origin)`.
/// Supports canonical and locale-prefixed paths:
/// - `https://huangguoai.com/video/15469`
/// - `https://huangguoai.com/video/15469/`
/// - `https://huangguoai.com/video/15469/ep-3/`
/// - `https://huangguoai.com/en/video/21245`
/// - `https://huangguoai.com/en/video/21245/ep-3/`
pub fn parse_huangguoai_url(url: &str) -> Option<(String, Option<u32>, String)> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    let scheme = &trimmed[..scheme_end];
    let after_scheme = &trimmed[scheme_end + 3..];
    let path_start = after_scheme.find('/')?;
    let host = &after_scheme[..path_start];
    if !host.to_ascii_lowercase().contains("huangguoai.com") {
        return None;
    }
    let origin = format!("{}://{}", scheme, host);

    let path_and_query = &after_scheme[path_start..];
    let path = path_and_query.split(&['?', '#'][..]).next().unwrap_or(path_and_query);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let video_idx = if segments.first().is_some_and(|s| s.eq_ignore_ascii_case("video")) {
        0
    } else if segments.len() >= 3
        && segments[1].eq_ignore_ascii_case("video")
        && segments[0].len() <= 10
        && segments[0]
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '_')
    {
        1
    } else {
        return None;
    };

    if segments.len() > video_idx + 1 {
        let video_id = segments[video_idx + 1].to_string();
        if video_id.is_empty() || !video_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let ep = segments
            .get(video_idx + 2)
            .and_then(|s| {
                if s.len() > 3 && s[..3].eq_ignore_ascii_case("ep-") {
                    s[3..].parse::<u32>().ok()
                } else {
                    None
                }
            });
        return Some((video_id, ep, origin));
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

#[derive(Deserialize)]
struct HelloResponse {
    v: u32,
    #[serde(rename = "type")]
    msg_type: String,
    kid: String,
    sid: String,
    server_pub: String,
    salt: String,
    site: String,
    server_time: i64,
}

#[derive(Serialize)]
struct CallRequest<'a> {
    v: u32,
    #[serde(rename = "type")]
    msg_type: &'a str,
    kid: &'a str,
    sid: &'a str,
    seq: u32,
    ts: i64,
    ciphertext: String,
}

#[derive(Deserialize)]
struct CallResponse {
    ciphertext: String,
}

#[derive(Deserialize)]
struct InnerHttpResponse {
    status: u16,
    body: String,
}

/// Performs a `dx150-edge-v1` ECDH P-256 + HKDF-SHA256 + AES-256-GCM encrypted playback API call.
async fn edge_playback_request(
    client: &reqwest::Client,
    origin: &str,
    api_path: &str,
) -> Result<serde_json::Value> {
    let endpoint = format!("{}/api/playback/request", origin.trim_end_matches('/'));

    let secret = EphemeralSecret::random(&mut OsRng);
    let client_pub_point = EncodedPoint::from(secret.public_key());
    let client_pub_b64 = URL_SAFE_NO_PAD.encode(client_pub_point.as_bytes());

    let hello_body = serde_json::json!({
        "v": 1,
        "type": "hello",
        "client_pub": client_pub_b64,
    })
    .to_string();

    let hello_res = client
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .header("Referer", format!("{}/", origin.trim_end_matches('/')))
        .body(hello_body)
        .send()
        .await?;

    if !hello_res.status().is_success() {
        return Err(AppError::Generic(format!(
            "Huangguoai handshake failed with HTTP {}",
            hello_res.status()
        )));
    }

    let hello_bytes = hello_res.bytes().await?;
    let hello: HelloResponse = serde_json::from_slice(&hello_bytes)
        .map_err(|e| AppError::Generic(format!("Invalid huangguoai hello JSON: {}", e)))?;
    if hello.v != 1 || hello.msg_type != "hello" {
        return Err(AppError::Generic(
            "Invalid huangguoai handshake response".to_string(),
        ));
    }

    let server_pub_bytes = URL_SAFE_NO_PAD
        .decode(hello.server_pub.as_bytes())
        .map_err(|e| AppError::Generic(format!("Invalid server_pub base64: {}", e)))?;
    let server_pub_key = PublicKey::from_sec1_bytes(&server_pub_bytes)
        .map_err(|e| AppError::Generic(format!("Invalid server P-256 key: {}", e)))?;

    let salt = URL_SAFE_NO_PAD
        .decode(hello.salt.as_bytes())
        .map_err(|e| AppError::Generic(format!("Invalid salt base64: {}", e)))?;

    let shared = secret.diffie_hellman(&server_pub_key);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared.raw_secret_bytes().as_slice());

    let info_base = format!(
        "dx150-edge-v1\nplayback\n{}\n{}\n{}",
        hello.site, hello.kid, hello.sid
    );

    let mut req_key = [0u8; 32];
    hk.expand(format!("{}\nreq", info_base).as_bytes(), &mut req_key)
        .map_err(|_| AppError::Generic("HKDF req_key derivation failed".to_string()))?;

    let mut res_key = [0u8; 32];
    hk.expand(format!("{}\nres", info_base).as_bytes(), &mut res_key)
        .map_err(|_| AppError::Generic("HKDF res_key derivation failed".to_string()))?;

    let seq: u32 = 1;
    let ts = hello.server_time;
    let mut iv_bytes = [0u8; 12];
    iv_bytes[8..12].copy_from_slice(&seq.to_be_bytes());
    let nonce = Nonce::from_slice(&iv_bytes);

    let inner_packet = serde_json::json!({
        "request": {
            "method": "POST",
            "path": api_path,
            "body": STANDARD.encode(b"{}"),
            "content_type": "application/json",
        }
    })
    .to_string();

    let aad_req = format!("{}\nreq\n{}\n{}", info_base, seq, ts);
    let req_cipher = Aes256Gcm::new_from_slice(&req_key)
        .map_err(|_| AppError::Generic("AES-GCM req_key init failed".to_string()))?;
    let encrypted = req_cipher
        .encrypt(
            nonce,
            Payload {
                msg: inner_packet.as_bytes(),
                aad: aad_req.as_bytes(),
            },
        )
        .map_err(|_| AppError::Generic("AES-GCM encryption failed".to_string()))?;

    let call_req = CallRequest {
        v: 1,
        msg_type: "call",
        kid: &hello.kid,
        sid: &hello.sid,
        seq,
        ts,
        ciphertext: URL_SAFE_NO_PAD.encode(&encrypted),
    };

    let call_body = serde_json::to_string(&call_req)
        .map_err(|e| AppError::Generic(format!("Failed to serialize call request: {}", e)))?;

    let call_res = client
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .header("Referer", format!("{}/", origin.trim_end_matches('/')))
        .body(call_body)
        .send()
        .await?;

    if !call_res.status().is_success() {
        return Err(AppError::Generic(format!(
            "Huangguoai playback call failed with HTTP {}",
            call_res.status()
        )));
    }

    let result_bytes = call_res.bytes().await?;
    let result: CallResponse = serde_json::from_slice(&result_bytes)
        .map_err(|e| AppError::Generic(format!("Invalid huangguoai call response JSON: {}", e)))?;
    let cipher_bytes = URL_SAFE_NO_PAD
        .decode(result.ciphertext.as_bytes())
        .map_err(|e| AppError::Generic(format!("Invalid response ciphertext: {}", e)))?;

    let aad_res = format!("{}\nres\n{}\n{}", info_base, seq, ts);
    let res_cipher = Aes256Gcm::new_from_slice(&res_key)
        .map_err(|_| AppError::Generic("AES-GCM res_key init failed".to_string()))?;
    let plaintext = res_cipher
        .decrypt(
            nonce,
            Payload {
                msg: cipher_bytes.as_slice(),
                aad: aad_res.as_bytes(),
            },
        )
        .map_err(|_| AppError::Generic("AES-GCM decryption failed".to_string()))?;

    let inner: InnerHttpResponse = serde_json::from_slice(&plaintext)
        .map_err(|e| AppError::Generic(format!("Invalid inner response JSON: {}", e)))?;

    let body_bytes = STANDARD
        .decode(inner.body.as_bytes())
        .map_err(|e| AppError::Generic(format!("Invalid inner body base64: {}", e)))?;
    let body_json: serde_json::Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| AppError::Generic(format!("Invalid playback JSON body: {}", e)))?;

    if inner.status >= 400 {
        let msg = body_json
            .get("msg")
            .or_else(|| body_json.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("Playback request rejected");
        return Err(AppError::Generic(format!(
            "Huangguoai playback HTTP {}: {}",
            inner.status, msg
        )));
    }

    Ok(body_json)
}

fn pick_stream_from_playback(json: &serde_json::Value) -> Option<String> {
    let streams = json.get("data")?.get("streams")?;
    for key in ["main", "hevc", "preview"] {
        if let Some(s) = streams.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.starts_with("http") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Resolves a huangguoai.com episode/video URL into a playable `.m3u8` stream URL.
pub async fn resolve_huangguoai_stream(url: &str, proxy: Option<&str>) -> Result<String> {
    let (video_id, ep_opt, origin) = parse_huangguoai_url(url)
        .ok_or_else(|| AppError::Generic("Invalid huangguoai.com video URL".to_string()))?;

    let client = build_http_client(proxy)?;

    let paths_to_try: Vec<String> = match ep_opt {
        Some(ep) => vec![format!("/api/videos/{}/episodes/{}/playback", video_id, ep)],
        None => vec![
            format!("/api/videos/{}/episodes/1/playback", video_id),
            format!("/api/videos/{}/playback", video_id),
        ],
    };

    let mut last_err = None;
    for path in paths_to_try {
        match edge_playback_request(&client, &origin, &path).await {
            Ok(json) => {
                if let Some(stream_url) = pick_stream_from_playback(&json) {
                    info!(
                        "Huangguoai resolved stream for {} ({}): {}",
                        video_id, path, stream_url
                    );
                    return Ok(stream_url);
                }
            }
            Err(e) => {
                warn!("Huangguoai playback attempt {} failed: {}", path, e);
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        AppError::Generic("No playable stream found in huangguoai playback response".to_string())
    }))
}

/// Extracts `<script id="{id}" ...>...</script>` JSON payload from HTML.
fn extract_script_json_by_id(html: &str, id: &str) -> Option<serde_json::Value> {
    let marker = format!("id=\"{}\"", id);
    let pos = html.find(&marker)?;
    let after_marker = &html[pos..];
    let gt = after_marker.find('>')?;
    let json_start = &after_marker[gt + 1..];
    let end = json_start.find("</script>")?;
    let raw_json = json_start[..end].trim();
    serde_json::from_str(raw_json).ok()
}

/// Extracts `<script id="videoInitialData" type="application/json">...</script>` from HTML.
pub fn extract_video_initial_data(html: &str) -> Option<serde_json::Value> {
    extract_script_json_by_id(html, "videoInitialData")
}

/// Rewrites an encrypted `coverSrc` image URL to the page's fast WebP CDN mirror
/// (`#crypto-image-config` -> `cdn.webp`) using the same rules as `CryptoImageRules.webpUrl`.
/// Falls back to `raw_cover` unchanged when WebP rewriting is disabled or inapplicable.
pub fn resolve_huangguoai_thumbnail_url(html: &str, raw_cover: &str, page_origin: &str) -> String {
    let Some(cfg) = extract_script_json_by_id(html, "crypto-image-config") else {
        return raw_cover.to_string();
    };
    let Some(webp) = cfg.get("cdn").and_then(|c| c.get("webp")) else {
        return raw_cover.to_string();
    };
    if webp.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
        return raw_cover.to_string();
    }
    let Some(base_raw) = webp.get("base").and_then(|v| v.as_str()).map(str::trim) else {
        return raw_cover.to_string();
    };
    if !(base_raw.starts_with("http://") || base_raw.starts_with("https://")) {
        return raw_cover.to_string();
    }
    let base = base_raw.trim_end_matches('/');
    let Some(hosts) = webp.get("hosts").and_then(|v| v.as_array()) else {
        return raw_cover.to_string();
    };
    let Ok(parsed) = reqwest::Url::parse(raw_cover) else {
        return raw_cover.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return raw_cover.to_string();
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return raw_cover.to_string();
    };
    let host_allowed = hosts
        .iter()
        .filter_map(|v| v.as_str())
        .any(|h| h.trim().eq_ignore_ascii_case(&host));
    if !host_allowed {
        return raw_cover.to_string();
    }
    let path = parsed.path();
    let lower_path = path.to_ascii_lowercase();
    let supported_ext = lower_path.ends_with(".jpg")
        || lower_path.ends_with(".jpeg")
        || lower_path.ends_with(".png")
        || lower_path.ends_with(".bmp");
    if !supported_ext || path.starts_with("/static/") {
        return raw_cover.to_string();
    }
    let cover_origin = format!("{}://{}", parsed.scheme(), host);
    if cover_origin.eq_ignore_ascii_case(page_origin.trim_end_matches('/'))
        && path.starts_with("/upload/")
    {
        return raw_cover.to_string();
    }
    format!("{}{}.webp", base, path)
}

/// Inspects a huangguoai.com video or series page and returns `VideoMetadata`.
pub async fn inspect_huangguoai(url: &str, proxy: Option<&str>) -> Result<VideoMetadata> {
    let (video_id, ep_opt, origin) = parse_huangguoai_url(url)
        .ok_or_else(|| AppError::Generic("Invalid huangguoai.com video URL".to_string()))?;

    let client = build_http_client(proxy)?;
    let resp = client
        .get(url)
        .header("Referer", format!("{}/", origin))
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(AppError::Generic(format!(
            "Huangguoai page returned HTTP {}",
            resp.status()
        )));
    }

    let html = resp.text().await?;
    let initial = extract_video_initial_data(&html);

    let base_title = initial
        .as_ref()
        .and_then(|v| v.get("title").and_then(|t| t.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Huangguoai Video {}", video_id));

    let thumbnail_url = initial
        .as_ref()
        .and_then(|v| {
            v.get("coverSrc")
                .or_else(|| v.get("posterSrc"))
                .and_then(|t| t.as_str())
        })
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("http"))
        .map(|raw| resolve_huangguoai_thumbnail_url(&html, &raw, &origin));

    let duration_seconds = initial
        .as_ref()
        .and_then(|v| {
            v.get("tracking")
                .and_then(|t| t.get("drama_duration").or_else(|| t.get("video_duration")))
                .and_then(|d| d.as_u64())
        });

    let total_episodes = initial
        .as_ref()
        .and_then(|v| {
            v.get("tracking")
                .and_then(|t| t.get("total_episode"))
                .and_then(|n| n.as_u64())
                .or_else(|| {
                    v.get("trackingEpisodes")
                        .and_then(|m| m.as_object())
                        .map(|o| o.len() as u64)
                })
        })
        .unwrap_or(1) as u32;

    let is_playlist = ep_opt.is_none() && total_episodes > 1;

    let mut playlist_entries = Vec::new();
    if is_playlist {
        for ep_num in 1..=total_episodes {
            let ep_url = if ep_num == 1 {
                format!("{}/video/{}/", origin, video_id)
            } else {
                format!("{}/video/{}/ep-{}/", origin, video_id, ep_num)
            };
            playlist_entries.push(PlaylistEntry {
                title: format!("{} - EP {:02}", base_title, ep_num),
                url: ep_url,
                referer: Some(format!("{}/", origin)),
            });
        }
    }

    let current_ep = ep_opt.unwrap_or(1);
    let display_title = if is_playlist {
        base_title
    } else if total_episodes > 1 {
        format!("{} - EP {:02}", base_title, current_ep)
    } else {
        base_title
    };

    // Resolve the playable .m3u8 stream for the target episode (or ep 1 for series)
    let target_ep_url = if ep_opt.is_some() {
        url.to_string()
    } else {
        format!("{}/video/{}/", origin, video_id)
    };
    let resolved_m3u8 = resolve_huangguoai_stream(&target_ep_url, proxy).await?;

    Ok(VideoMetadata {
        url: resolved_m3u8,
        title: display_title,
        content_length: None,
        content_type: Some("application/vnd.apple.mpegurl".to_string()),
        supports_ranges: true,
        is_extractor: true,
        duration_seconds,
        resolution: Some("HLS Stream".to_string()),
        ext: Some("mp4".to_string()),
        is_playlist,
        playlist_count: if is_playlist {
            playlist_entries.len()
        } else {
            0
        },
        playlist_entries,
        has_subtitles: false,
        subtitles_summary: "No subtitles".to_string(),
        thumbnail_url,
        fps: Some(30.0),
        vcodec: Some("H.264".to_string()),
        acodec: Some("AAC".to_string()),
        size_best: None,
        size_1080p: None,
        size_720p: None,
        size_480p: None,
        size_audio: None,
        referer: Some(format!("{}/", origin)),
        available_formats: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_huangguoai_url() {
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/video/15469"),
            Some((
                "15469".to_string(),
                None,
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/video/15469/ep-3/"),
            Some((
                "15469".to_string(),
                Some(3),
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/video/15469/ep-2/?autoRecommend=1"),
            Some((
                "15469".to_string(),
                Some(2),
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/en/video/21245"),
            Some((
                "21245".to_string(),
                None,
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/en/video/21245/"),
            Some((
                "21245".to_string(),
                None,
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/en/video/21245/ep-3/?autoRecommend=1"),
            Some((
                "21245".to_string(),
                Some(3),
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(
            parse_huangguoai_url("https://huangguoai.com/zh-cn/video/21245/EP-4"),
            Some((
                "21245".to_string(),
                Some(4),
                "https://huangguoai.com".to_string()
            ))
        );
        assert_eq!(parse_huangguoai_url("https://example.com/video/15469"), None);
        assert_eq!(parse_huangguoai_url("https://example.com/en/video/21245"), None);
    }

    #[test]
    fn test_extract_video_initial_data() {
        let html = r#"<html><body><script id="videoInitialData" type="application/json">{"title":"Test Drama","ep":1,"tracking":{"total_episode":3,"drama_duration":360}}</script></body></html>"#;
        let data = extract_video_initial_data(html).expect("should parse initial data");
        assert_eq!(data["title"], "Test Drama");
        assert_eq!(data["tracking"]["total_episode"], 3);
    }

    #[test]
    fn test_resolve_huangguoai_thumbnail_url() {
        let html = r#"<script id="crypto-image-config" type="application/json">{"cdn":{"webp":{"enabled":true,"base":"https://new2.bnghgs.cn","hosts":["pic.bnghgs.cn","huangguoai.com"]}}}</script>"#;
        let resolved = resolve_huangguoai_thumbnail_url(
            html,
            "https://pic.bnghgs.cn/upload_01/upload/20261205/2026120515482545474.jpeg?auth_key=abc",
            "https://huangguoai.com",
        );
        assert_eq!(
            resolved,
            "https://new2.bnghgs.cn/upload_01/upload/20261205/2026120515482545474.jpeg.webp"
        );

        let untouched = resolve_huangguoai_thumbnail_url(
            html,
            "https://other.example.com/poster.jpg",
            "https://huangguoai.com",
        );
        assert_eq!(untouched, "https://other.example.com/poster.jpg");
    }

    #[tokio::test]
    #[ignore]
    async fn test_inspect_huangguoai_localized_live() {
        let meta_en = inspect_huangguoai("https://huangguoai.com/en/video/21245", None)
            .await
            .expect("en url should inspect");
        let meta_default = inspect_huangguoai("https://huangguoai.com/video/21245", None)
            .await
            .expect("default url should inspect");
        let meta_series = inspect_huangguoai("https://huangguoai.com/en/video/17747", None)
            .await
            .expect("series url should inspect");
        assert!(meta_en.url.starts_with("http"));
        assert!(meta_en.url.contains(".m3u8"));
        assert!(meta_default.url.contains(".m3u8"));
        assert_eq!(meta_en.duration_seconds, meta_default.duration_seconds);
        assert!(meta_series.is_playlist);
        assert_eq!(meta_series.playlist_count, 3);
        let thumb_url = meta_series
            .thumbnail_url
            .as_deref()
            .expect("series should have thumbnail_url");
        assert!(
            thumb_url.ends_with(".webp"),
            "expected fast webp mirror URL, got: {}",
            thumb_url
        );
        let cached = crate::download_thumbnail_to_cache(thumb_url)
            .await
            .expect("series thumbnail should download, decrypt, and convert to PNG");
        assert!(cached.is_file(), "cached thumbnail file should exist");
        println!(
            "SERIES: title={:?}, eps={}, thumb_url={}, cached={:?}",
            meta_series.title, meta_series.playlist_count, thumb_url, cached
        );
    }
}
