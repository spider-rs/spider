//! A scrape, and a reader from `subscribe_unbounded`, must get every page the
//! crawl fetched, however late they read.

#![cfg(all(feature = "sync", not(feature = "decentralized")))]

use spider::website::Website;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serve a start page that links to `leaves` pages.
async fn serve(leaves: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let base = url.clone();

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let base = base.clone();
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
                let mut body = format!("<html><body><p>page</p>{links}</body></html>");
                if buf[..n].starts_with(b"GET /sitemap.xml ") {
                    let urls: String = (0..leaves)
                        .map(|i| format!("<url><loc>{base}{i}</loc></url>"))
                        .collect();
                    body = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{urls}</urlset>");
                }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_reader_gets_every_page() {
    let url = serve(1500).await;
    let mut website = Website::new(&url);
    let mut closed = website.subscribe_unbounded();
    closed.close();
    let mut pages = website.subscribe_unbounded();
    let mut ring = website.subscribe(16);
    // A guard taken later must not lose the reader or keep it open.
    let _guard = website.subscribe_guard();

    website.crawl_raw().await;
    website.unsubscribe();

    let mut urls = std::collections::HashSet::new();
    while let Some(page) = pages.recv().await {
        urls.insert(page.get_url().to_string());
    }
    assert_eq!(urls.len(), 1501);
    assert!(closed.recv().await.is_none());
    // The bounded channel still drops what its reader is too slow for.
    assert!(ring.recv().await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_ends_with_its_website_and_never_slows_the_crawl() {
    let url = serve(50).await;
    let mut website = Website::new(&url);
    let mut pages = website.subscribe_unbounded();
    // Nobody reads this one or counts its pages.
    let _ring = website.subscribe(16);

    let start = std::time::Instant::now();
    let mut copy = website.clone();
    tokio::spawn(async move { copy.crawl_raw().await })
        .await
        .unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    drop(website);

    let mut count = 0;
    while pages.recv().await.is_some() {
        count += 1;
    }
    assert_eq!(count, 51);
}

#[cfg(feature = "sitemap")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sitemap_crawl_gives_every_page() {
    let url = serve(40).await;

    let mut website = Website::new(&url);
    website.scrape_sitemap().await;
    assert!(website.get_pages().map_or(0, |p| p.len()) >= 40);

    let mut website = Website::new(&url);
    let mut pages = website.subscribe_unbounded();
    website.crawl_sitemap().await;
    website.unsubscribe();
    let mut urls = std::collections::HashSet::new();
    while let Some(page) = pages.recv().await {
        urls.insert(page.get_url().to_string());
    }
    assert!(urls.len() >= 40, "{}", urls.len());
}
