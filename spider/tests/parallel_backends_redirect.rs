//! A parallel browser backend against the crawl's visited check.
//!
//! The HTTP crawl task stops at a same-host redirect and the crawl loop
//! admits the target before any task fetches it. A browser backend racing
//! that fetch follows the redirect inside its navigation. When it won the
//! race its page replaced the hop, under the origin URL and with no final
//! URL, so the target skipped the visited check: two links that 301 to a
//! page the crawl also links to directly delivered that page three times.
//!
//! The backend's page now carries the URL the browser landed on as its
//! final URL, and the crawl loop admits it before delivery.
//!
//! The test launches a local headless Chrome as the backend. The primary
//! and the browser reach the site through two proxies, and the primary's
//! answers on the redirecting paths are slowed down, so the browser wins
//! those races. Skipped when no Chrome binary is found (set `CHROME_BIN`).
#![cfg(all(feature = "chrome", feature = "parallel_backends"))]

use spider::configuration::{BackendEndpoint, BackendEngine, ParallelBackendsConfig};
use spider::tokio;
use spider::website::Website;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const BASE: &str = "http://pb-redirect.test";

/// The page body marker of `/c`, the target both redirects reach.
const C_MARK: &str = "page-c-body";

const PATHS: &[&str] = &["/", "/a", "/b", "/c", "/d", "/e"];

fn route(path: &str) -> Option<String> {
    let page = |body: String| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let moved = |to: &str| {
        format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {BASE}{to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    // Large enough for a backend's page to clear the fast-accept score.
    let filler = "<p>filler text for a full page</p>".repeat(200);
    Some(match path {
        "/" => page(format!(
            r#"<html><body><a href="/a">a</a><a href="/b">b</a><a href="/c">c</a><a href="/d">d</a>{filler}</body></html>"#
        )),
        "/a" | "/b" => moved("/c"),
        "/c" => page(format!("<html><body>{C_MARK}{filler}</body></html>")),
        "/d" => moved("/e"),
        "/e" => page(format!("<html><body>page-e-body{filler}</body></html>")),
        _ => return None,
    })
}

/// A counting HTTP proxy that answers for [`BASE`] itself. `slow` delays
/// the redirecting paths.
struct Proxy {
    port: u16,
    hits: Arc<Vec<AtomicUsize>>,
}

impl Proxy {
    fn start(slow: bool) -> Self {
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
                    let mut buf = [0u8; 8192];
                    let read = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let target = request.split_whitespace().nth(1).unwrap_or("/");
                    let path = match target.split_once("://") {
                        Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
                        None => target,
                    }
                    .to_string();
                    if let Some(i) = PATHS.iter().position(|p| *p == path) {
                        counters[i].fetch_add(1, Ordering::SeqCst);
                    }
                    if slow && matches!(path.as_str(), "/a" | "/b" | "/d") {
                        std::thread::sleep(Duration::from_secs(3));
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

    fn addr(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn hits(&self, path: &str) -> usize {
        let i = PATHS.iter().position(|p| *p == path).expect("path");
        self.hits[i].load(Ordering::SeqCst)
    }
}

/// A headless Chrome with remote debugging on a free port, killed on drop.
struct Chrome {
    child: Child,
    ws: String,
    _profile: tempfile::TempDir,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn chrome_bin() -> Option<String> {
    if let Ok(bin) = std::env::var("CHROME_BIN") {
        return Some(bin);
    }
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .find(|p| std::path::Path::new(p).exists())
    .map(|p| p.to_string())
}

fn launch_chrome() -> Option<Chrome> {
    let bin = chrome_bin()?;
    let profile = tempfile::tempdir().ok()?;
    let mut child = Command::new(bin)
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "about:blank",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !sent {
                if let Some(at) = line.find("ws://") {
                    let _ = tx.send(line[at..].trim().to_string());
                    sent = true;
                }
            }
        }
    });
    let ws = rx.recv_timeout(Duration::from_secs(20)).ok();
    let mut chrome = Chrome {
        child,
        ws: String::new(),
        _profile: profile,
    };
    chrome.ws = ws?;
    Some(chrome)
}

/// One delivered page: its URL, its final URL, and whether it is `/c`'s.
type Delivered = (String, String, bool);

/// `/a` and `/b` 301 to `/c`, which the start page also links to; `/d` 301s
/// to `/e`, which nothing else links to. `/c` is delivered once, and `/d`
/// is still delivered as `url = /d`, `final = /e`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_redirect_targets_are_delivered_once() {
    let Some(chrome) = launch_chrome() else {
        return;
    };
    let primary = Proxy::start(true);
    let browser = Proxy::start(false);

    let mut website = Website::new(&format!("{BASE}/"));
    website
        .with_respect_robots_txt(false)
        .with_limit(20)
        .with_request_timeout(Some(Duration::from_secs(20)))
        .with_crawl_timeout(Some(Duration::from_secs(90)))
        .with_proxies(Some(vec![primary.addr()]));
    website.configuration.parallel_backends = Some(ParallelBackendsConfig {
        backends: vec![BackendEndpoint {
            engine: BackendEngine::Cdp,
            endpoint: Some(chrome.ws.clone()),
            binary_path: None,
            protocol: None,
            proxy: Some(browser.addr()),
        }],
        grace_period_ms: 500,
        enabled: true,
        fast_accept_threshold: 80,
        max_consecutive_errors: 50,
        connect_timeout_ms: 10_000,
        ..Default::default()
    });

    let mut rx = website.subscribe(256);
    let pages = tokio::spawn(async move {
        let mut pages: Vec<Delivered> = Vec::new();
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
    let pages = pages.await.expect("receiver");
    drop(chrome);

    let c_pages = pages.iter().filter(|p| p.2).count();
    assert_eq!(c_pages, 1, "/c must be delivered once: {pages:?}");
    assert!(browser.hits("/a") >= 1, "the browser backend never ran");

    let d = pages
        .iter()
        .filter(|p| p.0 == format!("{BASE}/d"))
        .collect::<Vec<_>>();
    assert_eq!(d.len(), 1, "/d must be delivered once: {pages:?}");
    assert_eq!(
        d[0].1,
        format!("{BASE}/e"),
        "/d must report /e as its final URL"
    );
}
