//! RFC 6265 / Netscape cookie-jar parsing, matching, and `Set-Cookie` merge
//! helpers for the pure-Rust HTTP backend (FP-152).

use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

const MAX_COOKIES: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CookieEntry {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub expires: u64,
    pub name: String,
    pub value: String,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Parses a single Netscape cookie-file line (`domain\tsubdomains\tpath\tsecure\texpires\tname\tvalue`),
/// optionally prefixed with `#HttpOnly_`. Also accepts a `Set-Cookie:` header line when `origin`
/// is supplied.
pub(crate) fn parse_cookie_line(raw: &str, origin: Option<&Url>) -> Option<CookieEntry> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed
        .strip_prefix("Set-Cookie:")
        .or_else(|| trimmed.strip_prefix("set-cookie:"))
    {
        return origin.and_then(|url| parse_set_cookie(rest.trim(), url));
    }
    let (http_only, body) = if let Some(rest) = trimmed.strip_prefix("#HttpOnly_") {
        (true, rest)
    } else if trimmed.starts_with('#') {
        return None;
    } else {
        (false, trimmed)
    };
    let parts: Vec<&str> = body.split('\t').collect();
    if parts.len() != 7 {
        return None;
    }
    let domain = parts[0].trim().trim_start_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    let include_subdomains = parts[1].eq_ignore_ascii_case("TRUE");
    let path = if parts[2].is_empty() {
        "/".to_owned()
    } else {
        parts[2].to_owned()
    };
    let secure = parts[3].eq_ignore_ascii_case("TRUE");
    let expires = parts[4].parse::<u64>().unwrap_or(0);
    let name = parts[5].trim().to_owned();
    let value = parts[6].to_owned();
    if name.is_empty() {
        return None;
    }
    Some(CookieEntry {
        domain,
        include_subdomains,
        path,
        secure,
        http_only,
        expires,
        name,
        value,
    })
}

pub(crate) fn format_cookie_line(entry: &CookieEntry) -> String {
    let prefix = if entry.http_only { "#HttpOnly_" } else { "" };
    let domain = if entry.include_subdomains {
        format!(".{}", entry.domain)
    } else {
        entry.domain.clone()
    };
    format!(
        "{prefix}{domain}\t{}\t{}\t{}\t{}\t{}\t{}",
        if entry.include_subdomains {
            "TRUE"
        } else {
            "FALSE"
        },
        entry.path,
        if entry.secure { "TRUE" } else { "FALSE" },
        entry.expires,
        entry.name,
        entry.value
    )
}

fn default_cookie_path(url: &Url) -> String {
    let path = url.path();
    if path.is_empty() || !path.starts_with('/') {
        return "/".to_owned();
    }
    match path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(idx) => path[..idx].to_owned(),
    }
}

fn domain_matches(host: &str, domain: &str, include_subdomains: bool) -> bool {
    let host = host.to_ascii_lowercase();
    if host == domain {
        return true;
    }
    if !include_subdomains {
        return false;
    }
    // Never subdomain-match raw IP literals.
    if host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    host.ends_with(domain)
        && host.len() > domain.len()
        && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

/// Parses an HTTP `Set-Cookie` header value scoped to `url`, rejecting cross-domain
/// cookies and cookies with empty names.
pub(crate) fn parse_set_cookie(header: &str, url: &Url) -> Option<CookieEntry> {
    let host = url.host_str()?.to_ascii_lowercase();
    let mut parts = header.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();

    let mut domain = host.clone();
    let mut include_subdomains = false;
    let mut path = default_cookie_path(url);
    let mut secure = false;
    let mut http_only = false;
    let mut expires: u64 = 0;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some((k, v)) = attr.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("domain") {
                let candidate = v.trim_start_matches('.').to_ascii_lowercase();
                if candidate.is_empty() || !domain_matches(&host, &candidate, true) {
                    return None;
                }
                domain = candidate;
                include_subdomains = true;
            } else if k.eq_ignore_ascii_case("path") {
                if v.starts_with('/') {
                    path = v.to_owned();
                }
            } else if k.eq_ignore_ascii_case("max-age") {
                if let Ok(secs) = v.parse::<i64>() {
                    expires = if secs <= 0 {
                        1 // expired sentinel
                    } else {
                        now_unix_secs().saturating_add(secs as u64)
                    };
                }
            } else if k.eq_ignore_ascii_case("expires")
                && expires == 0
                && let Some(ts) = crate::parse_http_date(v)
            {
                expires = if ts <= 0 { 1 } else { ts as u64 };
            }
        } else if attr.eq_ignore_ascii_case("secure") {
            secure = true;
        } else if attr.eq_ignore_ascii_case("httponly") {
            http_only = true;
        }
    }

    Some(CookieEntry {
        domain,
        include_subdomains,
        path,
        secure,
        http_only,
        expires,
        name: name.to_owned(),
        value: value.to_owned(),
    })
}

/// Builds a `Cookie` request header value from stored Netscape cookie lines
/// that match `url`.
pub(crate) fn cookie_header_for_url(lines: &[String], url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let is_https = url.scheme().eq_ignore_ascii_case("https");
    let req_path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    let now = now_unix_secs();

    let mut pairs = Vec::new();
    for line in lines {
        let Some(entry) = parse_cookie_line(line, Some(url)) else {
            continue;
        };
        if entry.secure && !is_https {
            continue;
        }
        if entry.expires != 0 && entry.expires <= now {
            continue;
        }
        if !domain_matches(host, &entry.domain, entry.include_subdomains) {
            continue;
        }
        if !path_matches(req_path, &entry.path) {
            continue;
        }
        pairs.push(format!("{}={}", entry.name, entry.value));
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Merges response `Set-Cookie` headers into `existing` Netscape cookie lines.
pub(crate) fn merge_set_cookies(
    existing: &[String],
    set_cookies: &[String],
    url: &Url,
) -> Vec<String> {
    if set_cookies.is_empty() {
        return existing.to_vec();
    }
    let now = now_unix_secs();
    let mut entries: Vec<CookieEntry> = existing
        .iter()
        .filter_map(|line| parse_cookie_line(line, Some(url)))
        .collect();

    for raw in set_cookies {
        let Some(entry) = parse_set_cookie(raw, url) else {
            continue;
        };
        entries.retain(|old| {
            !(old.name == entry.name && old.domain == entry.domain && old.path == entry.path)
        });
        if entry.expires == 0 || entry.expires > now {
            if entries.len() >= MAX_COOKIES {
                entries.remove(0);
            }
            entries.push(entry);
        }
    }

    entries.iter().map(format_cookie_line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_matches_and_merges_cookies() {
        let url = Url::parse("https://files.example.test/dir/a.bin").unwrap();
        let merged = merge_set_cookies(
            &[],
            &[
                "sid=alpha; Path=/dir; HttpOnly; Secure".into(),
                "other=beta; Domain=evil.test".into(),
            ],
            &url,
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(
            cookie_header_for_url(&merged, &url).as_deref(),
            Some("sid=alpha")
        );
        let http_url = Url::parse("http://files.example.test/dir/a.bin").unwrap();
        assert_eq!(cookie_header_for_url(&merged, &http_url), None);
        let other_path = Url::parse("https://files.example.test/other/a.bin").unwrap();
        assert_eq!(cookie_header_for_url(&merged, &other_path), None);
    }
}
