//! `web.search` (low) and `web.fetch` (medium, read-only).
//!
//! `web.search` goes through the injected [`WebSearchProvider`]:
//! no verified OpenCode web-search method exists on `ModelGateway`
//! (checked in AGT-02), so the shipped default provider is explicitly
//! unavailable; an operator may opt in to the self-hosted
//! [`SearXNGWebSearchProvider`] (F2) via `SEARXNG_BASE_URL` in
//! `apps/api`. Search results are untrusted data: titles/snippets are
//! bounded, control-scrubbed and secret-scrubbed, snippet HTML is
//! stripped, and result URLs must be credential-free http/https.
//! The full public-network (SSRF) check remains `web.fetch`'s job at
//! follow-up fetch time — the search provider does not claim it.
//!
//! `web.fetch` guards SSRF itself: http/https only, no URL
//! credentials, host resolved and every resolved address checked
//! against private/loopback/link-local/metadata/non-global ranges,
//! redirects re-checked per hop (the fetcher never follows them),
//! body capped at 2 MiB. URLs and bodies are never logged.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ishtar_core::ports::{
    FetchResponse, Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
    WebFetcher, WebSearchProvider, WebSearchResult,
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args::{bound, decode};
use crate::builtins::descriptor;

/// Maximum `web.fetch` body size (2 MiB, plan AGT-02).
pub const MAX_WEB_FETCH_BYTES: usize = 2 * 1024 * 1024;
/// Maximum redirect hops `web.fetch` will follow.
pub const MAX_WEB_FETCH_REDIRECTS: usize = 5;
/// Default/max `web.search` result count.
pub const MAX_WEB_SEARCH_RESULTS: usize = 10;

// ---------------------------------------------------------------------
// web.search
// ---------------------------------------------------------------------

/// Shipped default provider: honestly unavailable until a verified
/// search backend is wired. Never scrapes, never guesses.
pub struct UnavailableWebSearchProvider;

#[async_trait]
impl WebSearchProvider for UnavailableWebSearchProvider {
    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<WebSearchResult>, String> {
        Err("no web search provider is configured".to_owned())
    }
}

// ---------------------------------------------------------------------
// SearXNG provider (F2)
// ---------------------------------------------------------------------

/// Default `SEARXNG_TIMEOUT_MS` when unset/blank.
pub const DEFAULT_SEARXNG_TIMEOUT_MS: u64 = 10_000;
/// Maximum characters kept from a SearXNG result title.
pub const MAX_SEARXNG_TITLE_CHARS: usize = 500;
/// Maximum characters kept from a SearXNG result snippet.
pub const MAX_SEARXNG_SNIPPET_CHARS: usize = 1_000;
/// Maximum characters kept in a SearXNG result URL; longer URLs drop.
pub const MAX_SEARXNG_URL_CHARS: usize = 2_048;
/// Maximum SearXNG response body read into memory (2 MiB).
pub const MAX_SEARXNG_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// `WebSearchProvider` backed by a self-hosted SearXNG instance:
/// `GET {base}/search?q=…&format=json`, redirects never followed.
/// Every failure is a fixed code (`searxng_*`) — the query, the base
/// URL and the upstream body are never echoed into errors or logs.
/// Results are untrusted data and are scrubbed/bounded before use.
pub struct SearXNGWebSearchProvider {
    endpoint: Url,
    client: reqwest::Client,
}

/// Never prints the endpoint URL (operator config stays out of logs).
impl std::fmt::Debug for SearXNGWebSearchProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearXNGWebSearchProvider")
            .finish_non_exhaustive()
    }
}

impl SearXNGWebSearchProvider {
    /// Build from a base URL with the default timeout. Rejects
    /// non-http(s) schemes, embedded credentials, query/fragment,
    /// and missing hosts with `searxng_invalid_config`.
    pub fn new(base_url: &str) -> Result<Self, String> {
        Self::with_timeout_ms(base_url, DEFAULT_SEARXNG_TIMEOUT_MS)
    }

    /// Build with an explicit timeout in milliseconds (must be > 0).
    pub fn with_timeout_ms(base_url: &str, timeout_ms: u64) -> Result<Self, String> {
        Self::with_timeout(base_url, Duration::from_millis(timeout_ms))
    }

    /// Build with an explicit timeout (must be non-zero).
    pub fn with_timeout(base_url: &str, timeout: Duration) -> Result<Self, String> {
        if timeout.is_zero() {
            return Err("searxng_invalid_config".to_owned());
        }
        let base = parse_searxng_base_url(base_url)?;
        let endpoint = searxng_endpoint(&base)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .user_agent("ISHTAR web.search (SearXNG)")
            .build()
            .map_err(|_| "searxng_unavailable".to_owned())?;
        Ok(Self { endpoint, client })
    }
}

/// Parse a trusted operator base URL: http/https only, no embedded
/// credentials, no query/fragment, host required.
fn parse_searxng_base_url(raw: &str) -> Result<Url, String> {
    let invalid = || "searxng_invalid_config".to_owned();
    let url = Url::parse(raw.trim()).map_err(|_| invalid())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(invalid());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    if url.host_str().is_none_or(|host| host.is_empty()) {
        return Err(invalid());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid());
    }
    Ok(url)
}

/// Append the SearXNG `search` path to a validated base URL
/// (`http://host` → `http://host/search`,
/// `http://host/prefix/` → `http://host/prefix/search`).
fn searxng_endpoint(base: &Url) -> Result<Url, String> {
    let mut endpoint = base.clone();
    let mut segments = endpoint
        .path_segments_mut()
        .map_err(|_| "searxng_invalid_config".to_owned())?;
    segments.pop_if_empty();
    segments.push("search");
    drop(segments);
    Ok(endpoint)
}

/// Parse `SEARXNG_TIMEOUT_MS`: unset/blank keeps the default; any
/// other value must be a positive integer.
pub fn parse_searxng_timeout_ms(raw: Option<&str>) -> Result<Duration, String> {
    match raw {
        None => Ok(Duration::from_millis(DEFAULT_SEARXNG_TIMEOUT_MS)),
        Some(value) if value.trim().is_empty() => {
            Ok(Duration::from_millis(DEFAULT_SEARXNG_TIMEOUT_MS))
        }
        Some(value) => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .ok_or_else(|| "searxng_invalid_config".to_owned()),
    }
}

/// apps/api opt-in wiring (values read from the environment by the
/// caller): a nonempty `SEARXNG_BASE_URL` wires SearXNG, anything
/// absent/blank/invalid leaves the honest unavailable provider —
/// never an insecure fallback. Invalid config is logged with a fixed
/// code only; the raw URL is never logged.
pub fn web_search_provider_from_values(
    base_url: Option<&str>,
    timeout_ms: Option<&str>,
) -> Arc<dyn WebSearchProvider> {
    let Some(raw) = base_url.map(str::trim).filter(|v| !v.is_empty()) else {
        return Arc::new(UnavailableWebSearchProvider);
    };
    let timeout = match parse_searxng_timeout_ms(timeout_ms) {
        Ok(timeout) => timeout,
        Err(code) => {
            tracing::warn!(code = %code, "SEARXNG configuration invalid; web search disabled");
            return Arc::new(UnavailableWebSearchProvider);
        }
    };
    match SearXNGWebSearchProvider::with_timeout(raw, timeout) {
        Ok(provider) => Arc::new(provider),
        Err(code) => {
            tracing::warn!(code = %code, "SEARXNG provider unavailable; web search disabled");
            Arc::new(UnavailableWebSearchProvider)
        }
    }
}

#[async_trait]
impl WebSearchProvider for SearXNGWebSearchProvider {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchResult>, String> {
        let limit = limit.clamp(1, MAX_WEB_SEARCH_RESULTS);
        let query = query.trim();
        if query.is_empty() {
            // A query-less request cannot be served by SearXNG.
            return Err("searxng_unavailable".to_owned());
        }
        let mut response = self
            .client
            .get(self.endpoint.clone())
            .query(&[("q", query), ("format", "json")])
            .send()
            .await
            .map_err(|_| "searxng_request_failed".to_owned())?;
        if !response.status().is_success() {
            return Err("searxng_http_error".to_owned());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "searxng_request_failed".to_owned())?
        {
            if body.len() + chunk.len() > MAX_SEARXNG_RESPONSE_BYTES {
                return Err("searxng_invalid_response".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| "searxng_invalid_json".to_owned())?;
        let entries = value
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| "searxng_invalid_response".to_owned())?;
        Ok(entries
            .iter()
            .filter_map(map_searxng_entry)
            .take(limit)
            .collect())
    }
}

/// Map one raw SearXNG result (`title`/`url`/`content`) or drop it
/// when anything required is missing/invalid. The result URL must be
/// credential-free http/https with a host; no private-network check
/// is claimed here (that remains `web.fetch`'s SSRF guard).
fn map_searxng_entry(entry: &Value) -> Option<WebSearchResult> {
    let object = entry.as_object()?;
    let title = clean_title(object.get("title")?.as_str()?);
    let url = valid_result_url(object.get("url")?.as_str()?)?;
    let snippet = clean_snippet(object.get("content")?.as_str()?);
    if title.is_empty() || snippet.is_empty() {
        return None;
    }
    Some(WebSearchResult {
        title,
        url,
        snippet,
    })
}

fn valid_result_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SEARXNG_URL_CHARS {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.host_str().is_none_or(|host| host.is_empty()) {
        return None;
    }
    let scrubbed = scrub_sensitive(url.as_str());
    if scrubbed.chars().count() > MAX_SEARXNG_URL_CHARS {
        return None;
    }
    Some(scrubbed)
}

fn clean_title(raw: &str) -> String {
    let controlled = scrub_control_chars(raw);
    let scrubbed = scrub_sensitive(&controlled);
    bound_chars(scrubbed.trim(), MAX_SEARXNG_TITLE_CHARS)
}

fn clean_snippet(raw: &str) -> String {
    let stripped = strip_html(raw);
    let controlled = scrub_control_chars(&stripped);
    let scrubbed = scrub_sensitive(&controlled);
    bound_chars(scrubbed.trim(), MAX_SEARXNG_SNIPPET_CHARS)
}

/// Replace control characters with a space so upstream text cannot
/// smuggle terminal/log escapes into titles or snippets.
fn scrub_control_chars(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn bound_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Strip HTML tags (script/style bodies dropped entirely), then
/// decode HTML entities in a single left-to-right pass.
fn strip_html(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            out.push_str(&raw[i..]);
            break;
        };
        let start = i + rel;
        out.push_str(&raw[i..start]);
        let Some(end_rel) = bytes[start..].iter().position(|&b| b == b'>') else {
            break; // unterminated tag: drop the rest
        };
        let tag = &raw[start + 1..start + end_rel];
        let name = html_tag_name(tag);
        let closing = tag.trim_start().starts_with('/');
        let after_tag = start + end_rel + 1;
        if !closing && (name == "script" || name == "style") {
            let needle = format!("</{name}");
            let rest = &raw[after_tag..];
            let Some(close_at) = rest.to_ascii_lowercase().find(&needle) else {
                break; // unterminated script/style: drop the rest
            };
            let close_start = after_tag + close_at;
            let Some(gt) = bytes[close_start..].iter().position(|&b| b == b'>') else {
                break;
            };
            i = close_start + gt + 1;
        } else {
            i = after_tag;
        }
    }
    decode_html_entities(&out)
}

fn html_tag_name(tag: &str) -> String {
    tag.trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn decode_html_entities(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rel = bytes[i..]
                .iter()
                .position(|&b| b == b';')
                .filter(|r| *r <= 12);
            match rel.and_then(|rel| {
                decode_html_entity(&raw[i + 1..i + rel]).map(|text| (text, i + rel + 1))
            }) {
                Some((text, next)) => {
                    out.push_str(&text);
                    i = next;
                }
                None => {
                    out.push('&');
                    i += 1;
                }
            }
        } else {
            let ch = raw[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn decode_html_entity(entity: &str) -> Option<String> {
    let named: Option<&str> = match entity {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        "nbsp" => Some(" "),
        _ => None,
    };
    if let Some(named) = named {
        return Some(named.to_owned());
    }
    let codepoint = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        entity.strip_prefix('#')?.parse::<u32>().ok()?
    };
    char::from_u32(codepoint).map(|c| c.to_string())
}

/// Secret-shaped markers masked by [`scrub_sensitive`] (the brief's
/// conservative list; `ishtar-tools` cannot depend on
/// `ishtar-security`, which itself depends on this crate).
const SCRUB_SENSITIVE_MARKERS: &[&str] = &[
    "_execution_token",
    "execution_token",
    "executiontoken",
    "access_token",
    "accesstoken",
    "refresh_token",
    "refreshtoken",
    "master_key",
    "masterkey",
    "private_key",
    "privatekey",
    "authorization",
    "passphrase",
    "password",
    "api_key",
    "api-key",
    "api key",
    "apikey",
    "bearer",
    "secret",
    "token",
];

/// True when a full identifier is secret-shaped: it is exactly a
/// marker, or it ends with `_<marker>` (`authorization_token`,
/// `my_api_key`). Lookalikes such as `token_count`, `secrets` or
/// `api_key_id` are not secret-shaped and stay untouched.
fn scrub_is_secret_ident(ident_lower: &str) -> bool {
    SCRUB_SENSITIVE_MARKERS.iter().any(|marker| {
        ident_lower == *marker
            || ident_lower
                .strip_suffix(marker)
                .is_some_and(|prefix| prefix.ends_with('_'))
    })
}

fn scrub_is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Mask the value token starting at `start`; quoted values stop at
/// the closing quote. Returns the index just past the masked value.
fn scrub_mask_value(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let quote = bytes[start];
        let mut end = start + 1;
        while end < bytes.len() && bytes[end] != quote {
            end += 1;
        }
        end.min(bytes.len())
    } else {
        let mut end = start;
        while end < bytes.len()
            && !matches!(
                bytes[end],
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b'"'
                    | b'\''
                    | b','
                    | b';'
                    | b'&'
                    | b')'
                    | b']'
                    | b'}'
            )
        {
            end += 1;
        }
        end
    }
}

/// Mask URL passwords (`scheme://user:password@host`).
fn scrub_url_passwords_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(rel) = text[i..].find("://") {
            let scheme_end = i + rel + 3;
            let rest = &text[scheme_end..];
            if let Some(at) = rest.find('@') {
                let authority = &rest[..at];
                if let Some(colon) = authority.find(':') {
                    out.push_str(&text[i..scheme_end + colon + 1]);
                    out.push_str("[redacted]");
                    i = scheme_end + at;
                    continue;
                }
            }
            out.push_str(&text[i..scheme_end]);
            i = scheme_end;
        } else {
            out.push_str(&text[i..]);
            break;
        }
    }
    out
}

/// Replace secret values in free text with `[redacted]`: `Bearer …`,
/// `Authorization: Bearer …`, quoted or separator (`=`/`:`) pairs for
/// the known markers, bare keywords, and URL passwords. Longest-identifier
/// lookalikes such as `token_count` are left alone.
fn scrub_sensitive(text: &str) -> String {
    let with_urls_masked = scrub_url_passwords_in_text(text);
    let lower = with_urls_masked.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(with_urls_masked.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let mut best: Option<(usize, &'static str)> = None;
        for marker in SCRUB_SENSITIVE_MARKERS {
            let mut from = i;
            while let Some(rel) = lower[from..].find(marker) {
                let at = from + rel;
                let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
                if boundary {
                    let better = match best {
                        None => true,
                        Some((best_at, best_marker)) => {
                            at < best_at || (at == best_at && marker.len() > best_marker.len())
                        }
                    };
                    if better {
                        best = Some((at, marker));
                    }
                    break;
                }
                from = at + 1;
            }
        }
        let Some((at, marker)) = best else {
            out.push_str(&with_urls_masked[i..]);
            break;
        };
        out.push_str(&with_urls_masked[i..at]);

        let mut ident_end = at + marker.len();
        while ident_end < bytes.len() && scrub_is_ident_byte(bytes[ident_end]) {
            ident_end += 1;
        }
        let ident_is_exact = ident_end == at + marker.len();

        let mut after = ident_end;
        while after < bytes.len() && matches!(bytes[after], b' ' | b'\t' | b'"' | b'\'') {
            after += 1;
        }
        let has_separator = after < bytes.len() && matches!(bytes[after], b':' | b'=');
        let ident_lower = &lower[at..ident_end];
        let secret_ident = ident_is_exact || scrub_is_secret_ident(ident_lower);
        let bare_bearer = ident_lower == "bearer" && after > ident_end;
        let bare_keyword =
            secret_ident && after > ident_end && !has_separator && ident_lower != "bearer";

        if secret_ident && (has_separator || bare_bearer || bare_keyword) {
            let value_start_raw = if has_separator { after + 1 } else { ident_end };
            let mut value_start = value_start_raw;
            while value_start < bytes.len()
                && matches!(bytes[value_start], b' ' | b'\t' | b'"' | b'\'')
            {
                value_start += 1;
            }
            out.push_str(&with_urls_masked[at..value_start]);
            let quoted =
                value_start > value_start_raw && matches!(bytes[value_start - 1], b'"' | b'\'');
            let value_end = scrub_mask_value(&with_urls_masked, value_start);
            let first_token = &lower[value_start..value_end.min(lower.len())];
            let auth_scheme = ident_lower == "authorization"
                && (first_token == "bearer" || first_token == "basic");
            if quoted {
                out.push_str("[redacted]");
                if value_end < bytes.len() {
                    out.push(bytes[value_end] as char);
                }
                i = (value_end + 1).min(bytes.len());
            } else if auth_scheme {
                out.push_str(&with_urls_masked[value_start..value_end]);
                let mut second = value_end;
                while second < bytes.len() && matches!(bytes[second], b' ' | b'\t') {
                    second += 1;
                }
                out.push_str(&with_urls_masked[value_end..second]);
                let second_end = scrub_mask_value(&with_urls_masked, second);
                out.push_str("[redacted]");
                i = second_end;
            } else {
                out.push_str("[redacted]");
                i = value_end;
            }
            if i <= at {
                i = at + marker.len();
            }
        } else {
            out.push_str(&with_urls_masked[at..ident_end]);
            i = ident_end;
        }
    }
    out
}

pub struct SearchTool {
    descriptor: ToolDescriptor,
    provider: Arc<dyn WebSearchProvider>,
}

impl SearchTool {
    pub fn new(provider: Arc<dyn WebSearchProvider>) -> Self {
        Self {
            descriptor: descriptor(
                "web.search",
                "Web search",
                "Search the web through the configured provider, with capped results.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "maxLength": 1000},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_WEB_SEARCH_RESULTS}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "results": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": {"type": "string"},
                                    "url": {"type": "string"},
                                    "snippet": {"type": "string"}
                                },
                                "required": ["title", "url", "snippet"],
                                "additionalProperties": false
                            }
                        },
                        "truncated": {"type": "boolean"}
                    },
                    "required": ["query", "results", "truncated"],
                    "additionalProperties": false
                }),
                Risk::Low,
            ),
            provider,
        }
    }
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl ToolExecutor for SearchTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: SearchArgs = decode(&args)?;
        let limit = args.limit.unwrap_or(5).min(MAX_WEB_SEARCH_RESULTS);
        let results = self
            .provider
            .search(&args.query, limit)
            .await
            .map_err(|error| ToolError::Unavailable(bound(error)))?;
        let truncated = results.len() > limit;
        let results: Vec<Value> = results
            .into_iter()
            .take(limit)
            .map(|hit| json!({"title": hit.title, "url": hit.url, "snippet": hit.snippet}))
            .collect();
        Ok(ToolOutput::new(json!({
            "query": args.query,
            "results": results,
            "truncated": truncated,
        })))
    }
}

// ---------------------------------------------------------------------
// web.fetch
// ---------------------------------------------------------------------

pub struct FetchTool {
    descriptor: ToolDescriptor,
    fetcher: Arc<dyn WebFetcher>,
}

impl FetchTool {
    pub fn new(fetcher: Arc<dyn WebFetcher>) -> Self {
        Self {
            descriptor: descriptor(
                "web.fetch",
                "Fetch URL",
                "Fetch an http(s) URL with SSRF protection (private/loopback/link-local/metadata addresses blocked, redirects re-checked, 2 MiB cap).",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "minLength": 1, "maxLength": 4096}
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"},
                        "status": {"type": "integer", "minimum": 100, "maximum": 599},
                        "content_type": {"type": ["string", "null"]},
                        "body": {"type": "string"},
                        "truncated": {"type": "boolean"}
                    },
                    "required": ["url", "status", "content_type", "body", "truncated"],
                    "additionalProperties": false
                }),
                Risk::Medium,
            ),
            fetcher,
        }
    }
}

#[derive(Deserialize)]
struct FetchArgs {
    url: String,
}

#[async_trait]
impl ToolExecutor for FetchTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: FetchArgs = decode(&args)?;
        let mut current = validate_public_url(&args.url).await?;
        let mut redirects = 0usize;
        loop {
            let response = self
                .fetcher
                .get(current.as_str())
                .await
                .map_err(|error| ToolError::Failed(bound(error)))?;
            if (300..400).contains(&response.status) {
                let Some(location) = header_value(&response.headers, "location") else {
                    return Ok(fetch_output(current, response));
                };
                redirects += 1;
                if redirects > MAX_WEB_FETCH_REDIRECTS {
                    return Err(ToolError::coded(
                        "web_fetch_redirect_limit",
                        "too many redirects",
                    ));
                }
                let next = current
                    .join(&location)
                    .map_err(|_| ToolError::InvalidArgs("invalid redirect location".to_owned()))?;
                // Every hop is re-validated (scheme + SSRF) before
                // the next request is issued.
                current = validate_public_url(next.as_str()).await?;
                continue;
            }
            return Ok(fetch_output(current, response));
        }
    }
}

fn fetch_output(url: Url, response: FetchResponse) -> ToolOutput {
    let content_type = header_value(&response.headers, "content-type");
    let body = String::from_utf8_lossy(&response.body).into_owned();
    let truncated = response.truncated;
    let output = ToolOutput::new(json!({
        "url": url.to_string(),
        "status": response.status,
        "content_type": content_type,
        "body": body,
        "truncated": truncated,
    }));
    if truncated {
        ToolOutput::truncated(output.value)
    } else {
        output
    }
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Parse and SSRF-validate one URL (initial or redirect hop).
///
/// Rejects non-http(s) schemes (so `file://` never reaches a
/// fetcher), URL credentials, missing hosts, `localhost`, and any
/// host whose parsed/resolved addresses include a non-global
/// address (private, loopback, link-local incl. the cloud metadata
/// `169.254.169.254`, multicast, unspecified, documentation,
/// benchmarking, CGNAT, reserved). DNS failure fails closed.
pub async fn validate_public_url(raw: &str) -> Result<Url, ToolError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| ToolError::InvalidArgs("url is not a valid URL".to_owned()))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(ToolError::InvalidArgs(
            "only http and https URLs may be fetched".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ToolError::InvalidArgs(
            "URLs with embedded credentials are not allowed".to_owned(),
        ));
    }
    let host = url
        .host_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::InvalidArgs("url must include a host".to_owned()))?
        .to_owned();
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
        return Err(ssrf_blocked());
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    // IP literals resolve to themselves locally; hostnames go
    // through the system resolver. Either way every address is
    // checked — one bad address blocks the host.
    //
    // The URL parser has already canonicalised the host, so a
    // successful `IpAddr` parse here is exactly the `Host::Ipv4` /
    // `Host::Ipv6` case: construct the `SocketAddr` directly
    // instead of asking the resolver to DNS-resolve a literal
    // (which fails for IPv6 literals on some platforms and
    // misclassifies e.g. `[::1]` as a DNS failure rather than
    // an SSRF block). Only `Host::Domain` goes through DNS.
    // `host_str` is a slice of the serialised URL, so IPv6
    // literals keep their brackets (`[::1]`); strip them first.
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host.as_str());
    let addresses: Vec<SocketAddr> = if let Ok(ip) = literal.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(iter) => iter.collect(),
            Err(_) => {
                return Err(ToolError::coded(
                    "web_fetch_dns_failed",
                    "could not resolve the URL host",
                ));
            }
        }
    };
    if addresses.is_empty() {
        return Err(ToolError::coded(
            "web_fetch_dns_failed",
            "could not resolve the URL host",
        ));
    }
    if addresses.iter().any(|addr| is_blocked_ip(addr.ip())) {
        return Err(ssrf_blocked());
    }
    Ok(url)
}

fn ssrf_blocked() -> ToolError {
    ToolError::coded("ssrf_blocked", "URL resolves to a non-public address")
}

/// True when `ip` is not a globally routable unicast address and
/// must never be fetched (SSRF guard, ADR security baseline §8).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            // IPv4-mapped addresses are judged by the embedded v4.
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped);
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local(segments[0])
                || is_link_local_v6(segments[0])
                || is_documentation_v6(segments)
                || is_benchmarking_v6(segments)
        }
    }
}

fn is_blocked_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // covers 169.254.169.254 metadata
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || a == 0 // 0.0.0.0/8 "this host"
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF special
        || (a == 192 && b == 0 && c == 2) // documentation TEST-NET-1
        || (a == 192 && b == 31 && c == 196) // AS112
        || (a == 192 && b == 52 && c == 193) // AMT
        || (a == 192 && b == 88 && c == 99) // deprecated 6to4 relay
        || (a == 198 && (18..=19).contains(&b)) // benchmarking 198.18.0.0/15
        || (a == 198 && b == 51 && c == 100) // documentation TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // documentation TEST-NET-3
        || a >= 240 // reserved 240.0.0.0/4
}

fn is_unique_local(first: u16) -> bool {
    (first & 0xfe00) == 0xfc00 // fc00::/7
}

fn is_link_local_v6(first: u16) -> bool {
    (first & 0xffc0) == 0xfe80 // fe80::/10
}

fn is_documentation_v6(segments: [u16; 8]) -> bool {
    segments[0] == 0x2001 && segments[1] == 0x0db8 // 2001:db8::/32
}

fn is_benchmarking_v6(segments: [u16; 8]) -> bool {
    segments[0] == 0x2001 && segments[1] == 0x0002 // 2001:2::/48
}

// ---------------------------------------------------------------------
// Production fetcher (reqwest, redirects never followed here)
// ---------------------------------------------------------------------

/// `reqwest`-backed [`WebFetcher`]: no redirect following (the tool
/// re-validates each hop), 30 s timeout, body capped at 2 MiB while
/// streaming. The SSRF guard lives in the tool; this adapter fetches
/// exactly the one validated URL it is given.
pub struct ReqwestWebFetcher {
    client: reqwest::Client,
}

impl ReqwestWebFetcher {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .user_agent("ISHTAR web.fetch")
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { client })
    }
}

#[async_trait]
impl WebFetcher for ReqwestWebFetcher {
    async fn get(&self, url: &str) -> Result<FetchResponse, String> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        let mut body = Vec::new();
        let mut truncated = false;
        let mut stream = response;
        while let Some(chunk) = stream.chunk().await.map_err(|error| error.to_string())? {
            if body.len() + chunk.len() > MAX_WEB_FETCH_BYTES {
                let keep = MAX_WEB_FETCH_BYTES.saturating_sub(body.len());
                body.extend_from_slice(&chunk[..keep]);
                truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(FetchResponse {
            status,
            headers,
            body,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_ip_ranges_cover_ssrf_targets() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "fc00::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_blocked_ip(ip), "{blocked} must be blocked");
        }
        for allowed in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_blocked_ip(ip), "{allowed} must be allowed");
        }
    }

    #[test]
    fn scrub_sensitive_masks_secret_shapes_and_spares_lookalikes() {
        for (case, sentinel) in [
            ("api_key=SENT", "SENT"),
            ("apikey=SENT", "SENT"),
            ("Bearer SENT", "SENT"),
            ("password: SENT", "SENT"),
            ("secret=SENT", "SENT"),
            ("token=SENT", "SENT"),
            ("AUTHORIZATION=Bearer SENT", "SENT"),
            ("Authorization: Bearer SENT", "SENT"),
            ("private_key=SENT", "SENT"),
            ("access_token=SENT", "SENT"),
            ("refresh_token=SENT", "SENT"),
            ("master_key=SENT", "SENT"),
            ("passphrase=SENT", "SENT"),
            ("_execution_token=SENT", "SENT"),
            ("execution_token: SENT", "SENT"),
            ("\"password\": \"SENT\"", "SENT"),
            ("https://user:SENT@example.com/x", "SENT"),
        ] {
            let scrubbed = scrub_sensitive(case);
            assert!(!scrubbed.contains(sentinel), "{case} -> {scrubbed}");
            assert!(scrubbed.contains("[redacted]"), "{case} -> {scrubbed}");
        }
        assert_eq!(scrub_sensitive("created project 42"), "created project 42");
        assert_eq!(scrub_sensitive("token_count=42"), "token_count=42");
        assert_eq!(scrub_sensitive("secrets of the sea"), "secrets of the sea");
        for (case, sentinel) in [
            ("accessToken=SENT", "SENT"),
            ("api-key=SENT", "SENT"),
            ("authorization_token=SENT", "SENT"),
        ] {
            let scrubbed = scrub_sensitive(case);
            assert!(!scrubbed.contains(sentinel), "{case} -> {scrubbed}");
        }
    }

    #[test]
    fn strip_html_removes_tags_scripts_styles_and_decodes_entities() {
        assert_eq!(strip_html("A <b>bold</b> result"), "A bold result");
        assert_eq!(
            strip_html("x &lt; y &amp; z &gt; w &quot;q&quot; &#39;s&#39; &#65;&#x42;"),
            "x < y & z > w \"q\" 's' AB"
        );
        assert_eq!(strip_html("<script>alert(1)</script>keep"), "keep");
        assert_eq!(strip_html("<style>.a{color:red}</style>keep"), "keep");
        assert_eq!(strip_html("a<!-- comment -->b"), "ab");
        assert_eq!(strip_html("unterminated <b"), "unterminated ");
        // Single pass: &amp;lt; decodes to &lt;, not <.
        assert_eq!(strip_html("&amp;lt;"), "&lt;");
    }

    #[test]
    fn parse_searxng_base_url_accepts_only_clean_http_bases() {
        for raw in [
            "http://127.0.0.1:8888",
            "https://example.com",
            "https://example.com/searxng/",
        ] {
            assert!(parse_searxng_base_url(raw).is_ok(), "{raw}");
        }
        for raw in [
            "ftp://example.com",
            "http://user@example.com",
            "http://user:pass@example.com",
            "https://example.com/?q=1",
            "https://example.com/#frag",
            "",
            "example.com",
        ] {
            assert_eq!(
                parse_searxng_base_url(raw).unwrap_err(),
                "searxng_invalid_config",
                "{raw}"
            );
        }
    }
}
