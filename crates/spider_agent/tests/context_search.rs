#![cfg(feature = "search_context")]

use spider_agent::{
    Agent, AgentError, ContextProvider, SearchError, SearchOptions, SearchProvider, TimeRange,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

const KEY: &str = "synthetic-\"\\-context-key";

async fn exchange(
    body: &str,
    status: u16,
    options: SearchOptions,
) -> (Result<spider_agent::SearchResults, SearchError>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let response = body.to_owned();
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                let size: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if bytes.len() >= end + 4 + size {
                    break;
                }
            }
        }
        tx.send(String::from_utf8(bytes).unwrap()).unwrap();
        let head = format!("HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len());
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(response.as_bytes());
    });
    let provider =
        ContextProvider::new(KEY).with_api_url(format!("http://{address}/v1/web/search"));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let result = provider
        .search("Rust documentation", &options, &client)
        .await;
    let request = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    server.join().unwrap();
    (result, request)
}

#[tokio::test]
async fn native_http_contract_and_highlights() {
    let body = r#"{"results":[{"title":"Rust","url":"https://doc.rust-lang.org/","description":"Description","highlights":{"code":"SUCCESS","highlights":["Relevant Rust passage","Another passage"]}}]}"#;
    let options = SearchOptions::new()
        .with_limit(12)
        .with_country("US")
        .with_language("EN")
        .with_site_filter(vec!["rust-lang.org".into()])
        .with_exclude_domains(vec!["example.com".into()])
        .with_time_range(TimeRange::Week);
    let (result, request) = exchange(body, 200, options).await;
    let result = result.unwrap();
    assert_eq!(result.results[0].url, "https://doc.rust-lang.org/");
    assert_eq!(
        result.results[0].snippet.as_deref(),
        Some("Relevant Rust passage\nAnother passage")
    );
    assert_eq!(result.results[0].position, 1);
    assert!(result.metadata.is_none());
    assert!(request
        .to_lowercase()
        .contains(&format!("authorization: bearer {KEY}")));
    let json: serde_json::Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(json["query"], "Rust documentation");
    assert_eq!(json["numResults"], 12);
    assert_eq!(json["highlightsOptions"]["enabled"], true);
    assert_eq!(json["country"], "us");
    assert_eq!(json["languages"], serde_json::json!(["en"]));
    assert_eq!(json["includeDomains"], serde_json::json!(["rust-lang.org"]));
    assert_eq!(json["excludeDomains"], serde_json::json!(["example.com"]));
    assert_eq!(json["freshness"], "last_week");
    assert!(json.get("markdownOptions").is_none());
}

#[tokio::test]
async fn empty_and_unavailable_highlights_are_honest() {
    assert!(exchange(r#"{"results":[]}"#, 200, SearchOptions::default())
        .await
        .0
        .unwrap()
        .is_empty());
    for highlights in [
        "null",
        r#"{"code":"WEBSITE_ACCESS_ERROR","highlights":null}"#,
        r#"{"code":"SUCCESS","highlights":[]}"#,
    ] {
        let body = format!(
            r#"{{"results":[{{"title":"Rust","url":"https://doc.rust-lang.org/","description":"Description","highlights":{highlights}}}]}}"#
        );
        let result = exchange(&body, 200, SearchOptions::default())
            .await
            .0
            .unwrap();
        assert_eq!(
            result.results[0].snippet.as_deref(),
            Some("Search description: Description")
        );
    }
}

#[tokio::test]
async fn malformed_partial_and_oversized_responses_fail() {
    for body in [
        "null",
        "{}",
        r#"{"results":null}"#,
        r#"{"results":[],"partial":true}"#,
        r#"{"results":[],"partial":null}"#,
        r#"{"results":[null]}"#,
        r#"{"results":[{"title":null,"url":"https://example.com/"}]}"#,
        r#"{"results":[{"title":"x","url":"file:///tmp/private"}]}"#,
        r#"{"results":[{"title":"x","url":"https://u:p@example.com/"}]}"#,
        r#"{"results":[{"title":"x","url":"https://example.com/","highlights":{"code":"SUCCESS","highlights":[null]}}]}"#,
        r#"{"results":[{"title":"x","url":"https://example.com/","highlights":{"code":"SUCCESS","highlights":null}}]}"#,
        r#"{"results":[{"title":"x","url":"https://example.com/","highlights":{}}]}"#,
    ] {
        assert!(exchange(body, 200, SearchOptions::default())
            .await
            .0
            .is_err());
    }
    let oversized = format!("{{\"results\":[]}}{}", " ".repeat(2 * 1024 * 1024));
    assert!(exchange(&oversized, 200, SearchOptions::default())
        .await
        .0
        .is_err());
}

#[tokio::test]
async fn status_errors_and_debug_do_not_disclose_credentials() {
    let escaped = serde_json::to_string(KEY).unwrap();
    for status in [301, 400, 401, 402, 403, 429, 500] {
        let body = serde_json::json!({"error":KEY}).to_string();
        let error = exchange(&body, status, SearchOptions::default())
            .await
            .0
            .unwrap_err();
        if status == 401 || status == 403 {
            assert!(matches!(error, SearchError::AuthenticationFailed));
        }
        if status == 429 {
            assert!(matches!(error, SearchError::RateLimited));
        }
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains(KEY));
        assert!(!rendered.contains(&escaped[1..escaped.len() - 1]));
        assert!(std::error::Error::source(&error).is_none());
    }
    let debug = format!("{:?}", ContextProvider::new(KEY));
    assert!(!debug.contains(KEY));
    assert!(!debug.contains(&escaped[1..escaped.len() - 1]));
}

#[tokio::test]
async fn invalid_input_and_missing_agent_key_fail_before_http() {
    let provider = ContextProvider::new(KEY);
    let client = reqwest::Client::new();
    for query in ["".to_owned(), " ".to_owned(), "é".repeat(501)] {
        assert!(matches!(
            provider
                .search(&query, &SearchOptions::default(), &client)
                .await,
            Err(SearchError::InvalidQuery(_))
        ));
    }
    for options in [
        SearchOptions::new().with_limit(0),
        SearchOptions::new().with_limit(101),
        SearchOptions::new().with_time_range(TimeRange::Custom {
            start: "2026-01-01".into(),
            end: "2026-12-01".into(),
        }),
        SearchOptions::new().with_site_filter(vec!["example.com".into(); 101]),
    ] {
        assert!(matches!(
            provider.search("query", &options, &client).await,
            Err(SearchError::InvalidQuery(_))
        ));
    }
    for key in [
        "",
        " ",
        "<your-context-key>",
        "YOUR_CONTEXT_API_KEY",
        "key\nsecret",
    ] {
        let provider = ContextProvider::new(key);
        assert!(!provider.is_configured());
        assert!(matches!(
            provider
                .search("query", &SearchOptions::default(), &client)
                .await,
            Err(SearchError::AuthenticationFailed)
        ));
    }
    let agent = Agent::builder().with_search_context("").build().unwrap();
    assert!(matches!(
        agent.search("query").await,
        Err(AgentError::Search(SearchError::AuthenticationFailed))
    ));
}
