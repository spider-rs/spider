//! A scrape must keep every page its crawl fetched. The last pages are still
//! queued when the crawl ends, so each run here checks that none is dropped.

#![cfg(all(feature = "sync", not(feature = "decentralized")))]

use spider::website::Website;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serve a start page that links to `leaves` pages.
async fn serve(leaves: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let links: String = if buf[..n].starts_with(b"GET / ") {
                    (0..leaves)
                        .map(|i| format!("<a href=\"/{i}\">{i}</a>"))
                        .collect()
                } else {
                    String::new()
                };
                let body = format!("<html><body><p>page</p>{links}</body></html>");
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });

    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scrape_keeps_every_page() {
    // Many short crawls, then a few with more pages than can be in flight.
    for (leaves, runs) in [(7, 100), (400, 3)] {
        let url = serve(leaves).await;
        for run in 0..runs {
            let mut website = Website::new(&url);
            website.scrape_raw().await;
            let pages = website.get_pages().map_or(0, |p| p.len());
            assert_eq!(pages, leaves + 1, "run {run} lost a page");
        }
    }
}
