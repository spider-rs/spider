//! A custom `HttpFetchEngine` that follows redirects itself, against the
//! crawl's visited check.
//!
//! Spider's own client stops at a redirect hop inside a crawl task and the
//! crawl loop admits the target before any task fetches it. An engine owns
//! its transport, so it does the same by asking
//! `spider::fetch_engine::stop_at_redirect` from its redirect policy. Before
//! that hook the engine followed every redirect inside its fetch: two links
//! that 301 to a page the crawl also links to directly downloaded that page
//! three times.
//!
//! An engine that never asks still has each page delivered once: its
//! redirected page is admitted under its final URL before delivery.
use spider::fetch_engine::{
    carried_redirect_hops, stop_at_redirect, EngineError, EngineRequest, EngineResponse,
    HttpFetchEngine,
};
use spider::tokio;
use spider::website::Website;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The page body marker of `/c`, the target both redirects reach.
const C_MARK: &str = "page-c-body";

fn route(path: &str) -> Option<String> {
    let page = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let moved = |to: &str| {
        format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    Some(match path {
        "/" => page(
            r#"<html><body><a href="/a">a</a><a href="/b">b</a><a href="/c">c</a><a href="/d">d</a></body></html>"#,
        ),
        "/a" | "/b" => moved("/c"),
        "/c" => page(&format!("<html><body>{C_MARK}</body></html>")),
        "/d" => moved("/e"),
        "/e" => page("<html><body>page-e-body</body></html>"),
        _ => return None,
    })
}

const PATHS: &[&str] = &["/", "/a", "/b", "/c", "/d", "/e"];

/// A loopback server over [`route`] counting the hits on each path.
struct Server {
    port: u16,
    hits: Arc<Vec<AtomicUsize>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits: Arc<Vec<AtomicUsize>> =
            Arc::new(PATHS.iter().map(|_| AtomicUsize::new(0)).collect());
        let counters = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let counters = counters.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let read = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    if let Some(i) = PATHS.iter().position(|p| *p == path) {
                        counters[i].fetch_add(1, Ordering::SeqCst);
                    }
                    let response = route(&path).unwrap_or_else(|| {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    });
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        Self { port, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn hits(&self, path: &str) -> usize {
        let i = PATHS.iter().position(|p| *p == path).expect("path");
        self.hits[i].load(Ordering::SeqCst)
    }
}

/// An engine over its own reqwest client. `gated` asks spider at each
/// redirect hop; otherwise the client follows up to 10 hops on its own.
struct ReqwestEngine {
    client: spider::reqwest::Client,
}

impl ReqwestEngine {
    fn new(gated: bool) -> Self {
        use spider::reqwest::redirect::{Attempt, Policy};
        let policy = if gated {
            Policy::custom(|attempt: Attempt| {
                if attempt.previous().len() + carried_redirect_hops() > 10 {
                    attempt.error("too many redirects")
                } else if stop_at_redirect(attempt.url(), attempt.previous()) {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            })
        } else {
            Policy::limited(10)
        };
        let client = spider::reqwest::Client::builder()
            .redirect(policy)
            .no_proxy()
            .build()
            .expect("client");
        Self { client }
    }
}

#[async_trait::async_trait]
impl HttpFetchEngine for ReqwestEngine {
    async fn fetch(&self, req: EngineRequest<'_>) -> Result<EngineResponse, EngineError> {
        let res = self
            .client
            .get(req.url)
            .send()
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?;
        let status_code = res.status();
        let final_url = (res.url().as_str() != req.url).then(|| res.url().to_string());
        let headers = res.headers().clone();
        let body = res.bytes().await.map_err(|_| EngineError::Body)?.to_vec();
        Ok(EngineResponse {
            status_code,
            final_url,
            headers,
            body,
            served: true,
            ..Default::default()
        })
    }
}

/// One delivered page: its URL, its final URL, and whether it is `/c`'s.
type Delivered = (String, String, bool);

async fn crawl(server: &Server, engine: ReqwestEngine) -> Vec<Delivered> {
    let mut website = Website::new(&server.url("/"));
    website
        .with_respect_robots_txt(false)
        .with_limit(20)
        .with_request_timeout(Some(Duration::from_secs(10)))
        .with_crawl_timeout(Some(Duration::from_secs(60)))
        .with_fetch_engine(engine);
    let mut rx = website.subscribe(256);
    let pages = tokio::spawn(async move {
        let mut pages = Vec::new();
        while let Ok(page) = rx.recv().await {
            let is_c = page.get_html().contains(C_MARK);
            pages.push((
                page.get_url().to_string(),
                page.get_url_final().to_string(),
                is_c,
            ));
        }
        pages
    });
    website.crawl_raw().await;
    website.unsubscribe();
    pages.await.expect("receiver")
}

/// `/a` and `/b` 301 to `/c`, which the start page also links to. An engine
/// that asks at each hop downloads `/c` once, and `/c` is delivered once.
/// `/d` 301s to `/e`, which nothing else links to: it is still delivered,
/// as `url = /d`, `final = /e`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gated_engine_fetches_a_redirect_target_once() {
    let server = Server::start();
    let pages = crawl(&server, ReqwestEngine::new(true)).await;

    let c_pages = pages.iter().filter(|p| p.2).count();
    assert_eq!(c_pages, 1, "/c must be delivered once: {pages:?}");
    assert_eq!(
        server.hits("/c"),
        1,
        "/c must be downloaded once: {pages:?}"
    );
    assert_eq!(server.hits("/a"), 1);
    assert_eq!(server.hits("/b"), 1);

    let d = pages
        .iter()
        .filter(|p| p.0 == server.url("/d"))
        .collect::<Vec<_>>();
    assert_eq!(d.len(), 1, "/d must be delivered once: {pages:?}");
    assert_eq!(
        d[0].1,
        server.url("/e"),
        "/d must report /e as its final URL"
    );
    assert_eq!(server.hits("/e"), 1, "/e must be downloaded once");
    assert!(
        pages
            .iter()
            .all(|p| !p.0.ends_with("/e") || p.0 == server.url("/d")),
        "/e is reached only through /d: {pages:?}"
    );
}

/// An engine that follows redirects on its own still delivers each page
/// once: its redirected pages are admitted under their final URL first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn following_engine_delivers_each_page_once() {
    let server = Server::start();
    let pages = crawl(&server, ReqwestEngine::new(false)).await;

    let c_pages = pages.iter().filter(|p| p.2).count();
    assert_eq!(c_pages, 1, "/c must be delivered once: {pages:?}");
    let d = pages
        .iter()
        .filter(|p| p.0 == server.url("/d"))
        .collect::<Vec<_>>();
    assert_eq!(d.len(), 1, "/d must be delivered once: {pages:?}");
    assert_eq!(
        d[0].1,
        server.url("/e"),
        "/d must report /e as its final URL"
    );
}
