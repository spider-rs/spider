//! Crawl a site served from memory on loopback and print pages per second.
//!
//! `cargo run --release --example local_throughput`
//!
//! The site is a tree of generated HTML pages, about 4 KB each, served by a
//! small HTTP/1.1 server in this process. Nothing leaves the machine, so the
//! number measures the crawler and the loopback socket, not a network.
//! Set `PAGES` to change the size of the site (default 100,000).
extern crate spider;

use spider::website::Website;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Requests the server answered with a page. More than the page count means
/// the crawler fetched some page twice.
static SERVED: AtomicUsize = AtomicUsize::new(0);

/// Links from each page to its children in the tree. Set `BRANCH` to change it.
fn branch() -> usize {
    static BRANCH: OnceLock<usize> = OnceLock::new();
    *BRANCH.get_or_init(|| {
        std::env::var("BRANCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(24)
    })
}

/// Body text shared by every page, so a large site stays small in memory.
fn filler() -> Vec<u8> {
    let mut text = String::with_capacity(4096);
    while text.len() < 3400 {
        text.push_str("<p>Spider fetches this paragraph, parses it for links and moves on.</p>");
    }
    text.push_str("</body></html>");
    text.into_bytes()
}

/// The response headers and the part of a page that is its own: title and links.
fn render(index: usize, total: usize, filler_len: usize) -> Vec<u8> {
    let mut body = String::with_capacity(1024);
    body.push_str("<!doctype html><html><head><meta charset=\"utf-8\"><title>Page ");
    body.push_str(&index.to_string());
    body.push_str("</title></head><body><h1>Page ");
    body.push_str(&index.to_string());
    body.push_str("</h1><nav>");
    let branch = branch();
    for k in 1..=branch {
        let child = index * branch + k;
        if child < total {
            body.push_str(&format!("<a href=\"/p/{child}\">Page {child}</a> "));
        }
    }
    // A link back into the site, so pages are found more than once. Page 0 is
    // served at `/`, so the link skips `/p/0` and every URL is one page.
    let related = ((index * 7 + 3) % total).max(1);
    body.push_str(&format!("<a href=\"/p/{related}\">Related</a></nav>"));

    let mut response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
        body.len() + filler_len
    )
    .into_bytes();
    response.extend_from_slice(body.as_bytes());
    response
}

/// The page index a request line asks for: `/` is page 0, `/p/N` is page N.
fn requested(head: &[u8], total: usize) -> Option<usize> {
    let line = head.split(|b| *b == b'\r').next()?;
    let path = std::str::from_utf8(line).ok()?.split(' ').nth(1)?;
    if path == "/" {
        return Some(0);
    }
    let index = path.strip_prefix("/p/")?.parse::<usize>().ok()?;
    (index > 0 && index < total).then_some(index)
}

/// Answer requests on one keep-alive connection until the client closes it.
async fn serve(mut stream: TcpStream, pages: Arc<Vec<Vec<u8>>>, filler: Arc<Vec<u8>>) {
    const NOT_FOUND: &[u8] = b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let mut response = Vec::with_capacity(8192);

    loop {
        let end = loop {
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        response.clear();
        match requested(&buf[..end], pages.len()) {
            Some(index) => {
                SERVED.fetch_add(1, Ordering::Relaxed);
                response.extend_from_slice(&pages[index]);
                response.extend_from_slice(&filler);
            }
            None => response.extend_from_slice(NOT_FOUND),
        }
        if stream.write_all(&response).await.is_err() {
            return;
        }
        buf.drain(..end);
    }
}

#[tokio::main]
async fn main() {
    let total: usize = std::env::var("PAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);

    let filler = Arc::new(filler());
    let pages: Arc<Vec<Vec<u8>>> =
        Arc::new((0..total).map(|i| render(i, total, filler.len())).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let _ = stream.set_nodelay(true);
            tokio::spawn(serve(stream, pages.clone(), filler.clone()));
        }
    });

    let mut website = Website::new(&format!("http://{address}/"));
    let start = Instant::now();
    website.crawl().await;
    let elapsed = start.elapsed();

    let crawled = website.get_all_links_visited().await.len();
    println!(
        "crawled {crawled} of {total} pages in {elapsed:.2?}, {:.0} pages a second, {} requests served",
        crawled as f64 / elapsed.as_secs_f64(),
        SERVED.load(Ordering::Relaxed)
    );
}
