//! A crawl with a concurrency limit of 1 must request each link of a page,
//! also when the first page that it requests has no links.

use std::io::{Read, Write};
use std::net::TcpListener;

use spider::website::Website;

/// Starts a local server. `/` links to ten pages, and these pages have no
/// links. Returns the port.
fn start_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let body = if path == "/" {
                    let links: String = (0..10)
                        .map(|page| format!("<a href=\"/page-{page}.html\">page {page}</a>"))
                        .collect();
                    format!("<html><body>{links}</body></html>")
                } else {
                    "<html><body>no links</body></html>".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });

    port
}

#[tokio::test]
async fn a_concurrency_limit_of_one_requests_each_link() {
    let port = start_server();
    let mut website = Website::new(&format!("http://127.0.0.1:{port}/"));
    website.with_concurrency_limit(Some(1));

    website.crawl().await;

    // The start page and its ten links. Before the fix, the crawl stopped
    // after the first page with no links: the other nine links of the batch
    // were still waiting for the permit.
    let links = website.get_links();
    assert_eq!(links.len(), 11, "{links:?}");
}

/// The same crawl through `crawl_raw_send`, which runs on a clone of the
/// website, so the test counts the pages that reach the subscription.
#[tokio::test]
async fn a_concurrency_limit_of_one_sends_each_page() {
    let port = start_server();
    let url = format!("http://127.0.0.1:{port}/");
    let mut website = Website::new(&url);
    website.with_concurrency_limit(Some(1));
    website.configure_setup().await;

    let mut rx = website.subscribe(32);
    let pages = tokio::spawn(async move {
        let mut urls = std::collections::HashSet::new();
        while let Ok(page) = rx.recv().await {
            urls.insert(page.get_url().to_string());
        }
        urls
    });

    website.crawl_raw_send(None).await;
    website.unsubscribe();

    let urls = pages.await.unwrap();
    assert_eq!(urls.len(), 11, "{urls:?}");
}

/// The same crawl through `crawl_concurrent_cmd`, with `curl` as the fetcher.
#[cfg(feature = "cmd")]
#[tokio::test]
async fn a_concurrency_limit_of_one_runs_the_cmd_for_each_link() {
    let Ok(curl) = which_curl() else {
        eprintln!("curl not found, skipping");
        return;
    };
    let port = start_server();
    let mut website = Website::new(&format!("http://127.0.0.1:{port}/"));
    website.with_concurrency_limit(Some(1));

    website
        .crawl_concurrent_cmd(curl, vec!["-s".into(), "{url}".into()], &None)
        .await;

    let links = website.get_links();
    assert_eq!(links.len(), 11, "{links:?}");
}

#[cfg(feature = "cmd")]
fn which_curl() -> Result<std::path::PathBuf, ()> {
    ["/usr/bin/curl", "/bin/curl", "/usr/local/bin/curl"]
        .iter()
        .map(std::path::PathBuf::from)
        .find(|p| p.exists())
        .ok_or(())
}
