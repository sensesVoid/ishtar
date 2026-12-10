//! `SearXNGWebSearchProvider` tests: wiremock integration plus the
//! apps/api opt-in helper. No real network except loopback wiremock.

use std::path::PathBuf;
use std::sync::Arc;

use ishtar_core::ports::{ToolContext, WebSearchProvider};
use ishtar_tools::{
    MAX_SEARXNG_SNIPPET_CHARS, MAX_SEARXNG_TITLE_CHARS, SearXNGWebSearchProvider, ToolDeps,
    build_registry, web_search_provider_from_values,
};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn result(title: &str, url: &str, content: &str) -> serde_json::Value {
    json!({"title": title, "url": url, "content": content})
}

async fn mount_ok(server: &MockServer, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn searxng_maps_results_and_sends_q_and_format_json() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "ishtar"))
        .and(query_param("format", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": "ishtar",
            "results": [
                result("Ishtar Guide", "https://example.com/guide", "A <b>bold</b> result &amp; more."),
                result("Second", "http://example.com/two", "Plain snippet")
            ]
        })))
        .mount(&server)
        .await;

    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    let hits = provider.search("ishtar", 5).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "Ishtar Guide");
    assert_eq!(hits[0].url, "https://example.com/guide");
    assert_eq!(hits[0].snippet, "A bold result & more.");
    assert_eq!(hits[1].title, "Second");
    assert_eq!(hits[1].url, "http://example.com/two");
    assert_eq!(hits[1].snippet, "Plain snippet");
}

#[tokio::test]
async fn searxng_caps_limit_and_bounds_title_and_snippet() {
    let server = MockServer::start().await;
    let results: Vec<_> = (0..15)
        .map(|i| {
            result(
                &"t".repeat(600),
                &format!("https://example.com/{i}"),
                &"c".repeat(2000),
            )
        })
        .collect();
    mount_ok(&server, json!({"results": results})).await;

    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();

    let hits = provider.search("ishtar", 3).await.unwrap();
    assert_eq!(hits.len(), 3);

    // Limits are clamped to 1..=MAX_WEB_SEARCH_RESULTS (10).
    let hits = provider.search("ishtar", 999).await.unwrap();
    assert_eq!(hits.len(), 10);
    let hits = provider.search("ishtar", 0).await.unwrap();
    assert_eq!(hits.len(), 1);

    assert_eq!(hits[0].title.chars().count(), MAX_SEARXNG_TITLE_CHARS);
    assert_eq!(hits[0].snippet.chars().count(), MAX_SEARXNG_SNIPPET_CHARS);
}

#[tokio::test]
async fn searxng_drops_malformed_entries_and_invalid_result_urls() {
    let server = MockServer::start().await;
    mount_ok(
        &server,
        json!({"results": [
            result("Valid", "https://example.com/ok", "good snippet"),
            {"url": "https://example.com/no-title", "content": "x"},
            {"title": "No content", "url": "https://example.com/no-content"},
            {"title": "No url", "content": "x"},
            {"title": 42, "url": "https://example.com/num-title", "content": "x"},
            "junk",
            null,
            result("FTP", "ftp://example.com/x", "x"),
            result("Creds", "https://user:pass@example.com/x", "x"),
            result("Not url", "not a url", "x"),
            result("Scheme relative", "//example.com/x", "x"),
            result("   ", "https://example.com/blank-title", "x"),
            result("Empty snippet", "https://example.com/empty", "<b></b>"),
            result("Also valid", "http://example.com/also", "second good")
        ]}),
    )
    .await;

    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    let hits = provider.search("ishtar", 10).await.unwrap();
    let titles: Vec<&str> = hits.iter().map(|h| h.title.as_str()).collect();
    assert_eq!(titles, vec!["Valid", "Also valid"]);
}

#[tokio::test]
async fn searxng_http_error_and_redirect_do_not_follow_or_leak() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("UPSTREAMSECRETBODY SECRETQUERY"))
        .mount(&server)
        .await;
    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    let error = provider.search("SECRETQUERY", 5).await.unwrap_err();
    assert_eq!(error, "searxng_http_error");
    assert!(!error.contains("UPSTREAMSECRETBODY"));
    assert!(!error.contains("SECRETQUERY"));
    assert!(!error.contains("127.0.0.1"));

    // Redirects are never followed (Policy::none): a 302 is an HTTP error.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "https://example.com/elsewhere"),
        )
        .mount(&server)
        .await;
    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    assert_eq!(
        provider.search("ishtar", 5).await.unwrap_err(),
        "searxng_http_error"
    );
}

#[tokio::test]
async fn searxng_invalid_json_and_invalid_response_are_fixed_codes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json SECRETBODY"))
        .mount(&server)
        .await;
    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    let error = provider.search("SECRETQUERY", 5).await.unwrap_err();
    assert_eq!(error, "searxng_invalid_json");
    assert!(!error.contains("SECRETBODY"));
    assert!(!error.contains("SECRETQUERY"));

    for body in [
        json!({"nope": []}),
        json!({"results": {}}),
        json!([]),
        json!({"results": "nope"}),
    ] {
        let server = MockServer::start().await;
        mount_ok(&server, body).await;
        let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
        assert_eq!(
            provider.search("SECRETQUERY", 5).await.unwrap_err(),
            "searxng_invalid_response"
        );
    }
}

#[tokio::test]
async fn searxng_oversized_response_and_empty_query_are_fixed_codes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(2 * 1024 * 1024 + 1)))
        .mount(&server)
        .await;
    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    assert_eq!(
        provider.search("ishtar", 5).await.unwrap_err(),
        "searxng_invalid_response"
    );
    assert_eq!(
        provider.search("   ", 5).await.unwrap_err(),
        "searxng_unavailable"
    );
}

#[tokio::test]
async fn searxng_transport_failure_is_fixed_code_without_query() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let provider =
        SearXNGWebSearchProvider::with_timeout_ms(&format!("http://127.0.0.1:{port}"), 2000)
            .unwrap();
    let error = provider.search("SECRETQUERY", 5).await.unwrap_err();
    assert_eq!(error, "searxng_request_failed");
    assert!(!error.contains("SECRETQUERY"));
    assert!(!error.contains("127.0.0.1"));
}

#[tokio::test]
async fn searxng_scrubs_secrets_and_strips_html_in_snippet() {
    let server = MockServer::start().await;
    let title = "api_key=SENT01 Bearer SENT02 password: SENT03 secret=SENT04 token=SENT05 \
                 authorization=SENT06 private_key=SENT07 access_token=SENT08 \
                 refresh_token=SENT09 master_key=SENT10 passphrase=SENT11 \
                 _execution_token=SENT12 execution_token=SENT13 apikey=SENT14 \
                 Authorization: Bearer SENT15";
    mount_ok(
        &server,
        json!({"results": [result(
            title,
            "https://example.com/x?api_key=URLSENT&page=1",
            "<p>Hello <b>world</b> &lt;tag&gt; api_key=SNIPSENT1 \
             <script>alert(1)</script> Bearer SNIPSENT2 \
             <style>.x{color:red}</style> tail</p>"
        )]}),
    )
    .await;

    let provider = SearXNGWebSearchProvider::new(&server.uri()).unwrap();
    let hits = provider.search("ishtar", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    for sentinel in [
        "SENT01", "SENT02", "SENT03", "SENT04", "SENT05", "SENT06", "SENT07", "SENT08", "SENT09",
        "SENT10", "SENT11", "SENT12", "SENT13", "SENT14", "SENT15", "URLSENT",
    ] {
        assert!(!hits[0].title.contains(sentinel), "title leaked {sentinel}");
        assert!(!hits[0].url.contains(sentinel), "url leaked {sentinel}");
    }
    assert!(hits[0].title.contains("[redacted]"));
    assert!(hits[0].url.contains("[redacted]"));
    assert!(hits[0].url.contains("page=1"), "url: {}", hits[0].url);

    assert!(!hits[0].snippet.contains("SNIPSENT1"));
    assert!(!hits[0].snippet.contains("SNIPSENT2"));
    assert!(!hits[0].snippet.contains("<b>"));
    assert!(!hits[0].snippet.contains("<p>"));
    assert!(!hits[0].snippet.contains("alert(1)"), "script body leaked");
    assert!(!hits[0].snippet.contains("color:red"), "style body leaked");
    assert!(hits[0].snippet.contains("Hello world <tag>"));
    assert!(hits[0].snippet.contains("tail"));
    assert!(hits[0].snippet.contains("[redacted]"));
}

#[test]
fn searxng_rejects_invalid_base_urls_without_leaking() {
    for raw in [
        "ftp://example.com",
        "http://user:SENTINELPW@example.com",
        "http://user@example.com",
        "https://example.com/?q=1",
        "https://example.com/#frag",
        "not-a-url",
        "",
        "   ",
        "example.com",
        "//example.com",
        "http://",
    ] {
        let error = SearXNGWebSearchProvider::new(raw).unwrap_err();
        assert_eq!(error, "searxng_invalid_config", "base={raw}");
        assert!(!error.contains("SENTINELPW"), "base leaked into error");
    }
    for raw in [
        "http://127.0.0.1:8888",
        "https://example.com/searxng",
        "http://localhost:8080/",
        "https://example.com",
    ] {
        assert!(
            SearXNGWebSearchProvider::new(raw).is_ok(),
            "valid base rejected: {raw}"
        );
    }
    // Zero timeout is invalid config too.
    assert_eq!(
        SearXNGWebSearchProvider::with_timeout_ms("http://127.0.0.1:8888", 0).unwrap_err(),
        "searxng_invalid_config"
    );
}

#[tokio::test]
async fn searxng_base_url_path_prefix_appends_search() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/prefix/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [result("Prefixed", "https://example.com/p", "hit")]
        })))
        .mount(&server)
        .await;
    for base in [
        format!("{}/prefix", server.uri()),
        format!("{}/prefix/", server.uri()),
    ] {
        let provider = SearXNGWebSearchProvider::new(&base).unwrap();
        let hits = provider.search("ishtar", 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Prefixed");
    }
}

#[tokio::test]
async fn web_search_provider_from_values_opt_in_semantics() {
    // Absent / blank: unavailable provider, honest message.
    for base in [None, Some(""), Some("   ")] {
        let provider = web_search_provider_from_values(base, None);
        let error = provider.search("ishtar", 5).await.unwrap_err();
        assert_eq!(error, "no web search provider is configured");
    }

    // Invalid base: disabled (unavailable), never an insecure fallback,
    // and the raw config never appears in the error.
    let provider = web_search_provider_from_values(Some("ftp://user:SENTINELPW@example.com"), None);
    let error = provider.search("ishtar", 5).await.unwrap_err();
    assert_eq!(error, "no web search provider is configured");
    assert!(!error.contains("SENTINELPW"));

    let server = MockServer::start().await;
    mount_ok(
        &server,
        json!({"results": [result("Hit", "https://example.com/h", "snippet")]}),
    )
    .await;

    // Valid base + default timeout: wired.
    let provider = web_search_provider_from_values(Some(&server.uri()), None);
    let hits = provider.search("ishtar", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Hit");

    // Valid base + explicit positive timeout: wired.
    let provider = web_search_provider_from_values(Some(&server.uri()), Some("5000"));
    assert_eq!(provider.search("ishtar", 5).await.unwrap().len(), 1);

    // Invalid timeouts: disabled, not a silent default.
    for timeout in ["abc", "0", "-1", "1.5"] {
        let provider = web_search_provider_from_values(Some(&server.uri()), Some(timeout));
        let error = provider.search("ishtar", 5).await.unwrap_err();
        assert_eq!(
            error, "no web search provider is configured",
            "timeout={timeout}"
        );
    }
}

#[tokio::test]
async fn searxng_provider_powers_web_search_tool() {
    let server = MockServer::start().await;
    let results: Vec<_> = (0..3)
        .map(|i| {
            result(
                &format!("Hit {i}"),
                &format!("https://example.com/{i}"),
                "snippet",
            )
        })
        .collect();
    mount_ok(&server, json!({"results": results})).await;

    let mut deps = ToolDeps::unavailable(PathBuf::from(".dev/data"));
    deps.web_search = Arc::new(SearXNGWebSearchProvider::new(&server.uri()).unwrap());
    let registry = build_registry(deps).unwrap();
    let out = registry
        .execute(
            "web.search",
            ToolContext::new(Uuid::now_v7()),
            json!({"query": "ishtar", "limit": 2}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["query"], "ishtar");
    assert_eq!(out.value["results"].as_array().unwrap().len(), 2);
    // The provider already capped to the limit, so the tool-level
    // truncation flag (results beyond the limit) stays false here.
    assert_eq!(out.value["truncated"], false);
    let first = &out.value["results"][0];
    assert_eq!(first["title"], "Hit 0");
    assert_eq!(first["url"], "https://example.com/0");
    assert_eq!(first["snippet"], "snippet");
    // Tool output carries exactly title/url/snippet per result
    // (serde_json Map key order is sorted without preserve_order).
    let mut keys: Vec<&str> = first
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["snippet", "title", "url"]);
}
