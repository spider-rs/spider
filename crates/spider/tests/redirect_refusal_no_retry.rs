//! A redirect the client's redirect policy refuses is a decision, not a
//! transient failure. The URL that answered with the redirect must be
//! fetched once, never again by the retry loop.
//!
//! Two refusals share one path: a hop to an internal address (the SSRF
//! screen) and a chain longer than the redirect limit. Before the fix the
//! client's redirect error mapped to the catch-all 599, which is
//! retryable, and the crawl fetched the URL again for every retry in its
//! budget.
//!
//! The last test is the guard against overreach: an ordinary 503 is still
//! retried.
use spider::configuration::RedirectPolicy;
use spider::tokio;
use spider::website::Website;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The paths the server knows, each with its own hit counter.
const PATHS: &[&str] = &[
    "/", "/ssrf", "/loop0", "/loop1", "/loop2", "/loop3", "/loop4", "/flaky",
];

struct Server {
    port: u16,
    hits: Arc<HashMap<&'static str, AtomicUsize>>,
}

impl Server {
    fn hits(&self, path: &str) -> usize {
        self.hits
            .get(path)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or_default()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn reply(path: &str, root_links: &str) -> String {
    let redirect = |to: &str| {
        format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    let html = |status: &str, body: &str| {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    match path {
        "/" => html("200 OK", root_links),
        // The SSRF screen refuses a hop to the cloud metadata address.
        "/ssrf" => redirect("http://169.254.169.254/latest/meta-data/"),
        "/loop0" => redirect("/loop1"),
        "/loop1" => redirect("/loop2"),
        "/loop2" => redirect("/loop3"),
        "/loop3" => redirect("/loop4"),
        "/loop4" => html("200 OK", "<html><body>end of chain</body></html>"),
        "/flaky" => html("503 Service Unavailable", "<html><body>busy</body></html>"),
        _ => html("404 Not Found", ""),
    }
}

/// A loopback HTTP/1.1 server that counts every request per path. `root`
/// is the body of `/`.
async fn start_server(root: &'static str) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits: Arc<HashMap<&'static str, AtomicUsize>> =
        Arc::new(PATHS.iter().map(|p| (*p, AtomicUsize::new(0))).collect());
    let counters = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                continue;
            };
            let counters = counters.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|l| l.split(' ').nth(1))
                    .unwrap_or("/")
                    .to_string();
                if let Some(c) = counters.get(path.as_str()) {
                    c.fetch_add(1, Ordering::SeqCst);
                }
                let _ = socket.write_all(reply(&path, root).as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Server { port, hits }
}

/// A crawl with a retry budget large enough that one retry of a refused
/// redirect shows up as an extra hit.
fn website(start: &str) -> Website {
    let mut website = Website::new(start);
    website
        .with_respect_robots_txt(false)
        .with_retry(3)
        .with_limit(20)
        .with_request_timeout(Some(Duration::from_secs(5)))
        .with_crawl_timeout(Some(Duration::from_secs(60)));
    website
}

async fn crawl(mut website: Website) -> (Website, Duration) {
    let started = Instant::now();
    website.crawl_raw().await;
    (website, started.elapsed())
}

const ROOT_LINKS: &str = r#"<html><body>
<a href="/ssrf">ssrf</a>
<a href="/loop0">loop</a>
</body></html>"#;

/// Links on the start page lead to the refused redirects. Each is fetched
/// once and the crawl ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_redirect_links_are_fetched_once() {
    let server = start_server(ROOT_LINKS).await;
    let mut site = website(&server.url("/"));
    site.with_redirect_limit(2);

    let (_site, elapsed) = crawl(site).await;

    assert_eq!(server.hits("/"), 1, "start page fetched once");
    assert_eq!(server.hits("/ssrf"), 1, "SSRF-refused redirect retried");
    assert_eq!(
        server.hits("/loop0"),
        1,
        "over-limit redirect chain retried"
    );
    // The chain stops at the limit: /loop0, /loop1, /loop2 are followed and
    // the hop to /loop3 is refused.
    assert_eq!(server.hits("/loop3"), 0, "hop past the limit was fetched");
    assert!(
        elapsed < Duration::from_secs(10),
        "crawl took {elapsed:?}; a retry backoff ran"
    );
}

/// The start URL itself redirects to a refused target, under both redirect
/// policies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_redirect_start_url_is_fetched_once() {
    for policy in [RedirectPolicy::Loose, RedirectPolicy::Strict] {
        let server = start_server(ROOT_LINKS).await;
        let mut site = website(&server.url("/ssrf"));
        site.with_redirect_policy(policy.clone());

        let (_site, elapsed) = crawl(site).await;

        assert_eq!(
            server.hits("/ssrf"),
            1,
            "{policy:?}: start URL with a refused redirect fetched again"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "{policy:?}: crawl took {elapsed:?}; a retry backoff ran"
        );
    }
}

/// No regression: a transient 503 is still retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_server_error_is_still_retried() {
    let server = start_server(r#"<html><body><a href="/flaky">flaky</a></body></html>"#).await;
    let mut site = website(&server.url("/"));
    site.with_retry(1);

    let _ = crawl(site).await;

    assert_eq!(server.hits("/"), 1);
    assert!(
        server.hits("/flaky") >= 2,
        "a 503 must be retried, /flaky hit {} time(s)",
        server.hits("/flaky")
    );
}
