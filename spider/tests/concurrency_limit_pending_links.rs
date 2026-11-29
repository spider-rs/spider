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
