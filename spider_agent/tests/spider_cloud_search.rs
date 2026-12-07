#![cfg(feature = "search_spider_cloud")]

use spider_agent::{SearchError, SearchOptions, SearchProvider, SpiderCloudProvider};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

const KEY: &str = "synthetic-spider-cloud-key";

/// Serve one canned response and return the provider result plus the raw request.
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
        let head = format!(
            "HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(response.as_bytes());
    });
    let provider = SpiderCloudProvider::new(KEY).with_api_url(format!("http://{address}/search"));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let result = provider.search("rust crawler", &options, &client).await;
    let request = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    server.join().unwrap();
    (result, request)
}

#[tokio::test]
async fn hit_maps_rows_and_sends_contract() {
    let body = r#"{"content":[
        {"title":"Spider","url":"https://github.com/spider-rs/spider","description":"Web crawler"},
        {"title":"Docs","url":"https://docs.rs/spider","description":""},
        {"title":"Extra","url":"https://example.com/","description":"x"}
    ]}"#;
    let (result, request) = exchange(body, 200, SearchOptions::new().with_limit(2)).await;
    let result = result.unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result.results[0].url, "https://github.com/spider-rs/spider");
    assert_eq!(result.results[0].snippet.as_deref(), Some("Web crawler"));
    assert_eq!(result.results[0].position, 1);
    assert!(result.results[1].snippet.is_none());
    assert!(request
        .to_lowercase()
        .contains(&format!("authorization: bearer {KEY}")));
    let json: serde_json::Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(json["search"], "rust crawler");
    assert_eq!(json["num"], 2);
    assert_eq!(json["fetch_page_content"], false);
}

#[tokio::test]
async fn confirmed_empty_404_is_empty_not_error() {
    let body = r#"{"content":[],"reason":"no_results","status":404}"#;
    let result = exchange(body, 404, SearchOptions::default())
        .await
        .0
        .unwrap();
    assert!(result.is_empty());
}

#[tokio::test]
async fn degraded_empty_is_an_error() {
    let body = r#"{"content":[],"degraded":true,"reason":"engine_failure"}"#;
    assert!(matches!(
        exchange(body, 200, SearchOptions::default()).await.0,
        Err(SearchError::ProviderError(_))
    ));
}

#[tokio::test]
async fn status_errors_map_and_hide_the_key() {
    for (status, auth) in [
        (401, true),
        (403, true),
        (402, false),
        (429, false),
        (500, false),
    ] {
        let error = exchange(r#"{"error":"x"}"#, status, SearchOptions::default())
            .await
            .0
            .unwrap_err();
        if auth {
            assert!(matches!(error, SearchError::AuthenticationFailed));
        }
        if status == 429 {
            assert!(matches!(error, SearchError::RateLimited));
        }
        assert!(!format!("{error} {error:?}").contains(KEY));
    }
}

#[tokio::test]
async fn missing_key_fails_before_http() {
    let client = reqwest::Client::new();
    assert!(matches!(
        SpiderCloudProvider::new("")
            .search("q", &SearchOptions::default(), &client)
            .await,
        Err(SearchError::AuthenticationFailed)
    ));
}

/// Live call. Run with `SPIDER_CLOUD_API_KEY` set and `--ignored`.
#[tokio::test]
#[ignore]
async fn live_search_returns_results() {
    let Ok(key) = std::env::var("SPIDER_CLOUD_API_KEY") else {
        return;
    };
    let client = reqwest::Client::new();
    let results = SpiderCloudProvider::new(key)
        .search(
            "rust web crawler",
            &SearchOptions::new().with_limit(3),
            &client,
        )
        .await
        .unwrap();
    assert!(!results.is_empty());
    assert!(results.len() <= 3);
    assert!(results.results.iter().all(|r| r.url.starts_with("http")));
}
