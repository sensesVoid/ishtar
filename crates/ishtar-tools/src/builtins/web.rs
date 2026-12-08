//! `web.search` (low) and `web.fetch` (medium, read-only).
//!
//! `web.search` goes through the injected [`WebSearchProvider`]:
//! no verified OpenCode web-search method exists on `ModelGateway`
//! (checked in AGT-02), so the shipped provider is explicitly
//! unavailable instead of an invented backend or scraper.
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
    WebFetcher, WebSearchProvider,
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
    async fn search(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<ishtar_core::ports::WebSearchResult>, String> {
        Err("no web search provider is configured".to_owned())
    }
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
}
