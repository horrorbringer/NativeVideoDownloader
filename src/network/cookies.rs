use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{AppError, Result};

/// A single cookie parsed from a Netscape HTTP Cookie File (`cookies.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetscapeCookie {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub expires: i64,
    pub name: String,
    pub value: String,
}

/// Domain-scoped HTTP cookie store backed by a user-provided Netscape `cookies.txt` file.
#[derive(Debug, Clone, Default)]
pub struct CookieJar {
    cookies: Vec<NetscapeCookie>,
}

impl CookieJar {
    /// Parses Netscape HTTP Cookie File format (`cookies.txt`).
    ///
    /// Supports standard 7-column tab-separated entries as well as the `#HttpOnly_`
    /// prefix emitted by browsers and cookie export extensions.
    pub fn from_netscape_str(content: &str) -> Self {
        let mut cookies = Vec::new();

        for raw_line in content.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let line = if let Some(stripped) = trimmed.strip_prefix("#HttpOnly_") {
                stripped
            } else if trimmed.starts_with('#') {
                continue;
            } else {
                trimmed
            };

            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 7 {
                continue;
            }

            let domain = fields[0].trim().to_ascii_lowercase();
            let include_subdomains = fields[1].trim().eq_ignore_ascii_case("TRUE");
            let path = fields[2].trim();
            let secure = fields[3].trim().eq_ignore_ascii_case("TRUE");
            let expires = fields[4].trim().parse::<i64>().unwrap_or(0);
            let name = fields[5].trim();
            let value = fields[6..].join("\t");

            if domain.is_empty() || name.is_empty() {
                continue;
            }

            cookies.push(NetscapeCookie {
                domain,
                include_subdomains,
                path: if path.is_empty() {
                    "/".to_string()
                } else {
                    path.to_string()
                },
                secure,
                expires,
                name: name.to_string(),
                value,
            });
        }

        Self { cookies }
    }

    /// Loads and validates a Netscape `cookies.txt` file from disk.
    pub fn from_netscape_file(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(AppError::Generic(format!(
                "Cookies file not found: {}",
                path.display()
            )));
        }

        let content = std::fs::read_to_string(path).map_err(|e| {
            AppError::Generic(format!(
                "Failed to read cookies file '{}': {}",
                path.display(),
                e
            ))
        })?;

        let jar = Self::from_netscape_str(&content);
        if jar.is_empty() {
            return Err(AppError::Generic(
                "No valid Netscape cookie entries found in file. Export cookies in Netscape cookies.txt format.".to_string(),
            ));
        }

        Ok(jar)
    }

    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    pub fn domain_count(&self) -> usize {
        self.cookies
            .iter()
            .map(|c| c.domain.trim_start_matches('.'))
            .collect::<HashSet<_>>()
            .len()
    }

    /// Builds a `Cookie` request header value for `url` using only matching,
    /// non-expired cookies that satisfy domain, path, and `Secure` constraints.
    pub fn cookie_header_for_url(&self, url: &str) -> Option<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.cookie_header_for_url_at(url, now)
    }

    fn cookie_header_for_url_at(&self, url: &str, now_unix: i64) -> Option<String> {
        let parsed = reqwest::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let is_https = parsed.scheme().eq_ignore_ascii_case("https");
        let req_path = parsed.path();

        let mut pairs = Vec::new();
        for cookie in &self.cookies {
            if cookie.secure && !is_https {
                continue;
            }
            if cookie.expires > 0 && cookie.expires < now_unix {
                continue;
            }
            if !domain_matches(&host, &cookie.domain, cookie.include_subdomains) {
                continue;
            }
            if !path_matches(req_path, &cookie.path) {
                continue;
            }
            pairs.push(format!("{}={}", cookie.name, cookie.value));
        }

        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }
}

fn domain_matches(host: &str, cookie_domain: &str, include_subdomains: bool) -> bool {
    let clean_domain = cookie_domain.trim_start_matches('.');
    if clean_domain.is_empty() {
        return false;
    }

    if host == clean_domain {
        return true;
    }

    if include_subdomains || cookie_domain.starts_with('.') {
        if let Some(prefix) = host.strip_suffix(clean_domain) {
            return prefix.ends_with('.');
        }
    }

    false
}

fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if cookie_path == "/" {
        return true;
    }
    if req_path == cookie_path {
        return true;
    }
    if req_path.starts_with(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        return req_path[cookie_path.len()..].starts_with('/');
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_COOKIES: &str = "\
# Netscape HTTP Cookie File
# https://curl.se/docs/http-cookies.html

.example.com\tTRUE\t/\tTRUE\t2524608000\tsession_id\tabc123
#HttpOnly_api.example.com\tFALSE\t/v1\tTRUE\t0\tauth_token\tsecret_tok
example.com\tFALSE\t/\tFALSE\t1000000000\texpired_key\told_val
.other.org\tTRUE\t/\tFALSE\t0\tother_k\tother_v
";

    #[test]
    fn parses_netscape_entries_including_httponly() {
        let jar = CookieJar::from_netscape_str(SAMPLE_COOKIES);
        assert_eq!(jar.len(), 4);
        assert_eq!(jar.domain_count(), 3);
    }

    #[test]
    fn enforces_domain_subdomain_path_secure_and_expiry() {
        let jar = CookieJar::from_netscape_str(SAMPLE_COOKIES);
        let now = 1_700_000_000;

        // HTTPS subdomain + matching /v1 path gets both session_id and auth_token
        let hdr = jar
            .cookie_header_for_url_at("https://api.example.com/v1/items", now)
            .expect("expected cookies");
        assert!(hdr.contains("session_id=abc123"));
        assert!(hdr.contains("auth_token=secret_tok"));
        assert!(!hdr.contains("expired_key"));
        assert!(!hdr.contains("other_k"));

        // Non-matching path excludes /v1 cookie
        let root_hdr = jar
            .cookie_header_for_url_at("https://api.example.com/v2/items", now)
            .expect("expected root cookie");
        assert_eq!(root_hdr, "session_id=abc123");

        // HTTP request must NOT receive Secure cookies
        assert!(jar
            .cookie_header_for_url_at("http://api.example.com/v1/items", now)
            .is_none());

        // Lookalike domain must NOT match .example.com
        assert!(jar
            .cookie_header_for_url_at("https://evil-example.com/", now)
            .is_none());
    }
}
