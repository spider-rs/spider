//! Each page a crawl finds must reach the subscriber once, counted by its
//! final URL, and the fetch-once cases also require that the origin server
//! is asked for each page once.
//!
//! The site is served by a local HTTP proxy under the name `dup.test`. A
//! redirect to a loopback address is refused by the redirect guard, so the
//! crawl addresses a named host and the proxy answers for it.
//!
//! Every test sets `LINKS_VISITED_MEMORY_LIMIT` to 4, so the visited set
//! moves to disk after a few pages.
#![cfg(all(feature = "disk", feature = "sitemap"))]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use spider::website::Website;

const HOST: &str = "http://dup.test";

/// A response from the test site: status, `Location` header, body.
type Reply = (u16, Option<String>, String);

fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| std::env::set_var("LINKS_VISITED_MEMORY_LIMIT", "4"));
}

fn html(links: &[String]) -> Reply {
    let anchors: String = links
        .iter()
        .map(|href| format!("<a href=\"{href}\">{href}</a>"))
        .collect();
    (
        200,
        None,
        format!("<html><head><title>t</title></head><body>{anchors}</body></html>"),
    )
}

fn redirect(to: &str) -> Reply {
    (302, Some(to.to_string()), String::new())
}

fn not_found() -> Reply {
    (404, None, "not found".to_string())
}

fn sitemap(paths: &[&str]) -> Reply {
    let urls: String = paths
        .iter()
        .map(|path| format!("<url><loc>{HOST}{path}</loc></url>"))
        .collect();
    (
        200,
        None,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{urls}</urlset>"
        ),
    )
}

/// Pages `/p0` to `/p{count - 1}`, each linking to all of them.
fn mesh(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("/p{i}")).collect()
}

/// Requests the origin server answered, by path.
type Hits = Arc<Mutex<HashMap<String, usize>>>;

/// Starts a local HTTP proxy that serves `route` for every path of
/// `dup.test`. Returns the proxy URL.
fn start_site(route: fn(&str) -> Reply) -> String {
    start_counted_site(move |path, _| route(path)).0
}

/// Starts a local HTTP proxy that serves `route` for every path of
/// `dup.test` and counts the requests per path. `route` gets the path and
/// how many times it was requested before. Returns the proxy URL and the
/// counts.
fn start_counted_site<F>(route: F) -> (String, Hits)
where
    F: Fn(&str, usize) -> Reply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits: Hits = Default::default();
    let route = Arc::new(route);
    let counts = hits.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let route = route.clone();
            let counts = counts.clone();
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buf[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request);
                // A proxy request names the absolute URL.
                let target = request.split_whitespace().nth(1).unwrap_or("/");
                let path = match target.split_once("://") {
                    Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
                    None => target,
                };
                let before = {
                    let mut counts = counts.lock().unwrap();
                    let count = counts.entry(path.to_string()).or_default();
                    *count += 1;
                    *count - 1
                };
                let (status, location, body) = route(path, before);
                let reason = match status {
                    200 => "OK",
                    301 => "Moved Permanently",
                    302 => "Found",
                    503 => "Service Unavailable",
                    _ => "Not Found",
                };
                let content_type = if body.starts_with("<?xml") {
                    "application/xml"
                } else {
                    "text/html"
                };
                let mut location = location
                    .map(|to| format!("Location: {to}\r\n"))
                    .unwrap_or_default();
                // A permanent redirect an HTTP cache may keep and serve.
                if status == 301 {
                    location.push_str("Cache-Control: max-age=3600\r\n");
                }
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });

    (format!("http://127.0.0.1:{port}"), hits)
}

/// How many times the origin server answered `path`.
fn hits_of(hits: &Hits, path: &str) -> usize {
    hits.lock().unwrap().get(path).copied().unwrap_or_default()
}

/// Every path in `paths` reached the origin server exactly once.
fn assert_fetched_once(hits: &Hits, paths: &[&str]) {
    let counts = hits.lock().unwrap().clone();
    for path in paths {
        assert_eq!(
            counts.get(*path).copied().unwrap_or_default(),
            1,
            "{path} fetched a number of times other than once: {counts:?}"
        );
    }
}

fn website(start: &str, proxy: &str) -> Website {
    let mut website = Website::new(start);
    website
        .with_proxies(Some(vec![proxy.to_string()]))
        .with_request_timeout(Some(Duration::from_secs(10)));
    website
}

/// Collects the final URL of every page the website sends.
fn collect(website: &mut Website) -> tokio::task::JoinHandle<Vec<String>> {
    let mut rx = website.subscribe(16_384);
    tokio::spawn(async move {
        let mut urls = Vec::new();
        loop {
            match rx.recv().await {
                Ok(page) => urls.push(page.get_url_final().to_string()),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        urls
    })
}

/// Runs a crawl with an upper bound, since a crawl that re-admits pages
/// can run forever.
async fn bounded<F: std::future::Future<Output = ()>>(crawl: F) {
    let _ = tokio::time::timeout(Duration::from_secs(60), crawl).await;
}

fn assert_each_once(urls: &[String], expected: &[&str]) {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for url in urls {
        *counts.entry(url.as_str()).or_default() += 1;
    }
    let repeated: Vec<_> = counts.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        repeated.is_empty(),
        "pages sent more than once: {repeated:?}"
    );
    for path in expected {
        let url = format!("{HOST}{path}");
        assert!(
            counts.contains_key(url.as_str()),
            "{url} never sent: {counts:?}"
        );
    }
}

fn redirect_site(path: &str) -> Reply {
    match path {
        "/" => html(&["/a".into(), "/b".into(), "/c".into()]),
        "/a" | "/b" => redirect("/c"),
        "/c" => html(&["/".into()]),
        _ => not_found(),
    }
}

/// `/a` and `/b` redirect to `/c`, and `/` links to all three. The page at
/// `/c` was sent once for the link and once for each redirect.
#[tokio::test]
async fn a_redirect_target_is_sent_once() {
    init();
    let proxy = start_site(redirect_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/c"]);
}

fn start_site_routes(path: &str) -> Reply {
    match path {
        "/" => html(&["/".into(), "/about".into()]),
        "/about" => html(&["/".into(), "/home".into()]),
        "/start" => redirect("/home"),
        "/home" => html(&["/home".into(), "/start".into(), "/about".into()]),
        _ => not_found(),
    }
}

/// A start URL typed without the trailing slash, and a start URL that
/// redirects. A link back to the start page fetched and sent it again.
#[tokio::test]
async fn the_start_page_is_sent_once() {
    init();
    let proxy = start_site(start_site_routes);

    let mut website = website(HOST, &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect(&mut website);
    bounded(website.crawl_raw()).await;
    website.unsubscribe();
    assert_each_once(&pages.await.unwrap(), &["/", "/about"]);

    let mut website = self::website(&format!("{HOST}/start"), &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect(&mut website);
    bounded(website.crawl_raw()).await;
    website.unsubscribe();
    assert_each_once(&pages.await.unwrap(), &["/home", "/about"]);
}

fn shared_site(path: &str) -> Reply {
    match path {
        "/seed-a" | "/seed-b" => html(&mesh(40)),
        p if p.starts_with("/p") => html(&mesh(40)),
        _ => not_found(),
    }
}

/// Two websites that share one database through `setup_shared_db`, and the
/// path of that database.
async fn shared_pair(proxy: &str) -> (Website, Website, String) {
    let mut first = website(&format!("{HOST}/seed-a"), proxy);
    let mut second = website(&format!("{HOST}/seed-b"), proxy);
    let mut db = first.setup_database_handler();
    // Both websites hold a copy of the handler, so neither removes the file
    // on drop. The test removes it.
    db.set_persisted(true);
    // Open the pool before copying the handler, so both copies use it.
    db.get_db_pool().await;
    let db_path = spider::features::disk::get_db_path(&db.crawl_id);
    second.setup_shared_db(Box::new((*db).clone()));
    first.setup_shared_db(db);
    for website in [&mut first, &mut second] {
        website.with_shared_state(true).with_ignore_sitemap(true);
    }
    (first, second, db_path)
}

/// Two websites crawl at the same time and share one database. Each
/// checked the database and then stored the link in two steps, so both
/// could admit the same link. The race depends on timing, so the test runs
/// several rounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_database_admits_a_link_once() {
    init();
    let proxy = start_site(shared_site);

    for _ in 0..5 {
        let (mut first, mut second, db_path) = shared_pair(&proxy).await;
        let first_pages = collect(&mut first);
        let second_pages = collect(&mut second);

        bounded(async {
            tokio::join!(first.crawl_raw(), second.crawl_raw());
        })
        .await;
        first.unsubscribe();
        second.unsubscribe();
        let _ = std::fs::remove_file(db_path);

        let mut urls = first_pages.await.unwrap();
        urls.extend(second_pages.await.unwrap());
        let expected: Vec<String> = mesh(40);
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_each_once(&urls, &expected);
    }
}

/// The second of two websites that share a database starts after the
/// first one finished. Its setup emptied the shared table, so it crawled
/// and sent every page again.
#[tokio::test]
async fn a_second_crawl_keeps_the_shared_database() {
    init();
    let proxy = start_site(shared_site);
    let (mut first, mut second, db_path) = shared_pair(&proxy).await;
    let first_pages = collect(&mut first);
    let second_pages = collect(&mut second);

    bounded(first.crawl_raw()).await;
    bounded(second.crawl_raw()).await;
    first.unsubscribe();
    second.unsubscribe();
    let _ = std::fs::remove_file(db_path);

    let mut urls = first_pages.await.unwrap();
    urls.extend(second_pages.await.unwrap());
    let expected: Vec<String> = mesh(40);
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_each_once(&urls, &expected);
}

fn sitemap_site(path: &str) -> Reply {
    match path {
        "/" => html(&mesh(10)),
        "/sitemap.xml" => sitemap(&[
            "/", "/p0", "/p1", "/p2", "/p3", "/p4", "/p5", "/p6", "/p7", "/p8", "/p9", "/extra",
        ]),
        "/extra" => html(&[]),
        p if p.starts_with("/p") => html(&mesh(10)),
        _ => not_found(),
    }
}

/// The sitemap pass after a link crawl, with the visited set on disk. It
/// checked only the links in memory, so it fetched and sent the pages the
/// link crawl had sent.
#[tokio::test]
async fn the_sitemap_pass_skips_pages_already_sent() {
    init();
    let proxy = start_site(sitemap_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/p0", "/p9", "/extra"]);
}

fn sitemap_redirect_site(path: &str) -> Reply {
    match path {
        "/sitemap.xml" => sitemap(&["/r1", "/r2", "/c"]),
        "/r1" | "/r2" => redirect("/c"),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// Sitemap entries that redirect to a page the sitemap also lists.
#[tokio::test]
async fn a_sitemap_redirect_target_is_sent_once() {
    init();
    let proxy = start_site(sitemap_redirect_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    let pages = collect(&mut website);

    bounded(website.crawl_sitemap()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/c"]);
}

fn mesh_site(path: &str) -> Reply {
    match path {
        "/" => html(&mesh(12)),
        p if p.starts_with("/p") => html(&mesh(12)),
        _ => not_found(),
    }
}

/// No database, and more visited links than the memory limit. The links
/// past the limit were routed to a database that did not exist and lost,
/// so the crawl admitted them again and again.
#[tokio::test]
async fn links_past_the_memory_limit_without_a_database_are_kept() {
    init();
    let proxy = start_site(mesh_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_sqlite(false).with_ignore_sitemap(true);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/p0", "/p11"]);
}

/// `crawl_raw_send` crawls on a clone of the website. It checked the
/// database of the original but stored links in the clone's, so links the
/// clone had moved to disk were admitted again.
#[tokio::test]
async fn crawl_raw_send_checks_the_database_it_writes() {
    init();
    let proxy = start_site(mesh_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    website.configure_setup().await;
    let pages = collect(&mut website);

    bounded(website.crawl_raw_send(None)).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/p0", "/p11"]);
}

fn rewrite_site(path: &str) -> Reply {
    match path {
        "/" => html(&["/x?ref=1".into(), "/x?ref=2".into()]),
        "/x" => html(&[]),
        _ => not_found(),
    }
}

/// `on_link_find` maps two links to one URL. The crawl admitted both
/// links before the rewrite, so it fetched and sent that URL twice.
#[tokio::test]
async fn links_rewritten_to_one_url_are_sent_once() {
    init();
    let proxy = start_site(rewrite_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    website.set_on_link_find(|link, html| {
        let url = link
            .inner()
            .split('?')
            .next()
            .unwrap_or_default()
            .to_string();
        (url.into(), html)
    });
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/x"]);
}

/// A signature already stored is not allowed again.
#[tokio::test]
async fn a_stored_signature_is_not_allowed() {
    init();
    let mut website = Website::new(&format!("{HOST}/"));
    website.insert_signature(42).await;
    assert!(!website.is_signature_allowed(42).await);
    assert!(website.is_signature_allowed(7).await);
}

// Fetch once: the origin server is asked for each page once.

/// Websites at `starts` that share one database, and the path of that
/// database. See [`shared_pair`].
async fn shared_websites(starts: &[&str], proxy: &str) -> (Vec<Website>, String) {
    let mut websites: Vec<Website> = starts
        .iter()
        .map(|start| website(&format!("{HOST}{start}"), proxy))
        .collect();
    let mut db = websites[0].setup_database_handler();
    db.set_persisted(true);
    db.get_db_pool().await;
    let db_path = spider::features::disk::get_db_path(&db.crawl_id);
    for website in websites.iter_mut() {
        website.setup_shared_db(Box::new((*db).clone()));
        website.with_shared_state(true).with_ignore_sitemap(true);
    }
    (websites, db_path)
}

fn visited_target_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/c".into(), "/a".into()]),
        "/a" => redirect("/c"),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// `/a` redirects to `/c`, which the crawl visits through a link. The
/// client followed the redirect inside the fetch of `/a`, so `/c` was
/// downloaded twice.
#[tokio::test]
async fn a_redirect_to_a_visited_page_does_not_fetch_it() {
    init();
    let (proxy, hits) = start_counted_site(visited_target_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/c"]);
    assert_fetched_once(&hits, &["/", "/a", "/c"]);
}

fn two_redirects_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into(), "/b".into()]),
        "/a" | "/b" => redirect("/c"),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// `/a` and `/b` redirect to `/c` and are fetched at the same time. Both
/// fetches followed the redirect, so `/c` was downloaded twice.
#[tokio::test]
async fn two_redirects_in_flight_fetch_the_target_once() {
    init();
    let (proxy, hits) = start_counted_site(two_redirects_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    let mut rx = website.subscribe(1024);
    let pages = tokio::spawn(async move {
        let mut pages = Vec::new();
        while let Ok(page) = rx.recv().await {
            pages.push((page.get_url().to_string(), page.get_url_final().to_string()));
        }
        pages
    });

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let pages = pages.await.unwrap();
    let finals: Vec<String> = pages.iter().map(|(_, end)| end.clone()).collect();
    assert_each_once(&finals, &["/", "/c"]);
    assert_fetched_once(&hits, &["/", "/a", "/b", "/c"]);

    // The page of `/c` reports the link that led to it.
    let (url, _) = pages
        .iter()
        .find(|(_, end)| end == &format!("{HOST}/c"))
        .unwrap();
    assert!(
        [format!("{HOST}/a"), format!("{HOST}/b")].contains(url),
        "{url}"
    );
}

fn sitemap_hop_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/c".into()]),
        "/sitemap.xml" => sitemap(&["/r"]),
        "/r" => redirect("/c"),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// A sitemap entry redirects to a page the link crawl fetched. The sitemap
/// fetch followed the redirect and downloaded that page again.
#[tokio::test]
async fn a_sitemap_redirect_to_a_fetched_page_does_not_fetch_it() {
    init();
    let (proxy, hits) = start_counted_site(sitemap_hop_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/c"]);
    assert_fetched_once(&hits, &["/", "/r", "/c"]);
}

fn no_sitemap_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into()]),
        "/a" => html(&[]),
        _ => not_found(),
    }
}

/// Without `/sitemap.xml`, the sitemap pass fetched `/` again to look for a
/// sitemap link, though the link crawl had fetched it.
#[tokio::test]
async fn a_missing_sitemap_does_not_fetch_the_root_again() {
    init();
    let (proxy, hits) = start_counted_site(no_sitemap_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/a"]);
    assert_fetched_once(&hits, &["/", "/a", "/sitemap.xml"]);
}

fn restart_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&mesh(5)),
        p if p.starts_with("/p") => html(&mesh(5)),
        _ => not_found(),
    }
}

/// Websites sharing a database start at the same URL: one crawls, is
/// cleared with `clear()` and crawls again, then a sibling crawls. The
/// start page was fetched by every crawl.
#[tokio::test]
async fn a_restart_on_a_shared_database_does_not_fetch_the_start_page_again() {
    init();
    let (proxy, hits) = start_counted_site(restart_site);
    let (mut websites, db_path) = shared_websites(&["/", "/"], &proxy).await;
    let mut sibling = websites.pop().unwrap();
    let mut first = websites.pop().unwrap();
    let first_pages = collect(&mut first);
    let sibling_pages = collect(&mut sibling);

    bounded(first.crawl_raw()).await;
    first.clear();
    bounded(first.crawl_raw()).await;
    bounded(sibling.crawl_raw()).await;
    first.unsubscribe();
    sibling.unsubscribe();
    let _ = std::fs::remove_file(db_path);

    let mut urls = first_pages.await.unwrap();
    urls.extend(sibling_pages.await.unwrap());
    assert_fetched_once(&hits, &["/", "/p0", "/p1", "/p2", "/p3", "/p4"]);
    assert_each_once(&urls, &["/", "/p0", "/p4"]);
}

fn retry_start_site(path: &str, before: usize) -> Reply {
    match path {
        "/" if before == 0 => (503, None, "busy".to_string()),
        "/" => html(&["/a".into()]),
        "/a" => html(&[]),
        _ => not_found(),
    }
}

/// A start page that answers 503 gives its claim on a shared database back,
/// so the next crawl fetches it.
#[tokio::test]
async fn a_retryable_start_page_is_fetched_again() {
    init();
    let (proxy, hits) = start_counted_site(retry_start_site);
    let (mut websites, db_path) = shared_websites(&["/"], &proxy).await;
    let mut website = websites.pop().unwrap();
    website.with_retry(0);
    let mut rx = website.subscribe(1024);
    let pages = tokio::spawn(async move {
        let mut pages = Vec::new();
        while let Ok(page) = rx.recv().await {
            pages.push((page.get_url_final().to_string(), page.status_code.as_u16()));
        }
        pages
    });

    bounded(website.crawl_raw()).await;
    bounded(website.crawl_raw()).await;
    website.unsubscribe();
    let _ = std::fs::remove_file(db_path);

    let pages = pages.await.unwrap();
    assert!(
        pages.contains(&(format!("{HOST}/"), 200)),
        "start page never sent with 200: {pages:?}"
    );
    assert_eq!(hits_of(&hits, "/"), 2);
    assert_eq!(hits_of(&hits, "/a"), 1);
}

fn redirect_chain_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/r1".into()]),
        "/r1" => redirect("/r2"),
        "/r2" => redirect("/r3"),
        "/r3" => redirect("/r4"),
        "/r4" => redirect("/end"),
        "/end" => html(&[]),
        _ => not_found(),
    }
}

/// The redirect limit counts every hop of a chain, also when the crawl loop
/// fetches each hop as its own request.
#[tokio::test]
async fn the_redirect_limit_still_holds() {
    init();
    let (proxy, hits) = start_counted_site(redirect_chain_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true).with_redirect_limit(2);

    bounded(website.crawl_raw()).await;

    assert_fetched_once(&hits, &["/r1", "/r2", "/r3"]);
    assert_eq!(hits_of(&hits, "/r4"), 0);
    assert_eq!(hits_of(&hits, "/end"), 0);
}

/// A redirect to an internal address is still refused.
#[tokio::test]
async fn a_redirect_to_an_internal_address_is_still_refused() {
    init();
    let (internal, internal_hits) = start_counted_site(|_, _| html(&[]));
    let internal = format!("{internal}/y");
    let (proxy, hits) = start_counted_site(move |path, _| match path {
        "/" => html(&["/x".into()]),
        "/x" => redirect(&internal),
        _ => not_found(),
    });
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);

    bounded(website.crawl_raw()).await;

    assert_fetched_once(&hits, &["/", "/x"]);
    // A request the guard let through reaches the proxy or the internal server.
    assert_eq!(hits_of(&hits, "/y"), 0);
    assert_eq!(hits_of(&internal_hits, "/y"), 0);
}

/// Subscribes to `website` and collects `(url, final url, status)` of each page.
fn collect_pages(website: &mut Website) -> tokio::task::JoinHandle<Vec<(String, String, u16)>> {
    let mut rx = website.subscribe(1024);
    tokio::spawn(async move {
        let mut pages = Vec::new();
        loop {
            match rx.recv().await {
                Ok(page) => pages.push((
                    page.get_url().to_string(),
                    page.get_url_final().to_string(),
                    page.status_code.as_u16(),
                )),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        pages
    })
}

/// The page for `path` reports `path` and ends at `end`.
fn assert_reached(pages: &[(String, String, u16)], path: &str, end: &str) {
    let (url, end) = (format!("{HOST}{path}"), format!("{HOST}{end}"));
    assert!(
        pages.iter().any(|(u, f, _)| *u == url && *f == end),
        "no page for {url} ending at {end}: {pages:?}"
    );
}

fn budget_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into(), "/b".into()]),
        "/a" => redirect("/a/"),
        "/b" => redirect("/b/"),
        "/a/" | "/b/" => html(&[]),
        _ => not_found(),
    }
}

/// A redirect target is not charged to the page limit: the link that led to
/// it already was.
#[tokio::test]
async fn a_redirect_target_does_not_use_the_page_limit() {
    init();
    let (proxy, hits) = start_counted_site(budget_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true).with_limit(3);
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let pages = pages.await.unwrap();
    assert_reached(&pages, "/a", "/a/");
    assert_reached(&pages, "/b", "/b/");
    assert_fetched_once(&hits, &["/", "/a", "/b", "/a/", "/b/"]);
}

fn deep_redirect_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into()]),
        "/a" => redirect("/x/y"),
        "/x/y" => html(&[]),
        _ => not_found(),
    }
}

/// A redirect to a path deeper than the depth limit is still followed: the
/// limit applies to links, and the link was within it.
#[tokio::test]
async fn a_redirect_target_is_not_held_to_the_depth_limit() {
    init();
    let (proxy, hits) = start_counted_site(deep_redirect_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true).with_depth(1);
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_reached(&pages.await.unwrap(), "/a", "/x/y");
    assert_fetched_once(&hits, &["/", "/a", "/x/y"]);
}

/// The should-crawl callback sees pages, never a redirect a crawl task
/// stopped at.
#[tokio::test]
async fn the_should_crawl_callback_never_sees_a_stopped_redirect() {
    init();
    let (proxy, hits) = start_counted_site(visited_target_site);
    let seen: Arc<Mutex<Vec<u16>>> = Default::default();
    let mut website = website(&format!("{HOST}/"), &proxy);
    let record = seen.clone();
    website
        .with_ignore_sitemap(true)
        .with_on_should_crawl_callback_closure(Some(move |page: &spider::page::Page| {
            record.lock().unwrap().push(page.status_code.as_u16());
            true
        }));
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter().all(|status| !(300..400).contains(status)),
        "callback saw a redirect: {seen:?}"
    );
    assert!(pages
        .await
        .unwrap()
        .iter()
        .all(|(_, _, status)| *status == 200));
    assert_fetched_once(&hits, &["/", "/a", "/c"]);
}

fn cross_host_chain_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into(), "/b2".into()]),
        "/a" => redirect("/b"),
        "/b" | "/b2" => redirect("http://other.test/x"),
        "/x" => html(&[]),
        _ => not_found(),
    }
}

/// A redirect chain the crawl continues and that ends on another host
/// records that URL, so another link redirecting there does not send it
/// again.
#[tokio::test]
async fn a_chain_that_leaves_the_host_records_where_it_ends() {
    init();
    let (proxy, _) = start_counted_site(cross_host_chain_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let pages = pages.await.unwrap();
    assert_each_once(&pages, &["/"]);
    assert!(
        pages.contains(&"http://other.test/x".to_string()),
        "the chain's end was never sent: {pages:?}"
    );
}

fn sitemap_link_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => (
            200,
            None,
            format!(
                "<html><head><title>t</title>\
                 <link rel=\"sitemap\" href=\"{HOST}/maps/site.xml\"></head>\
                 <body></body></html>"
            ),
        ),
        "/maps/site.xml" => sitemap(&["/s"]),
        "/s" => html(&[]),
        _ => not_found(),
    }
}

/// Without `/sitemap.xml`, the sitemap named by the root page's
/// `<link rel="sitemap">` is still crawled, read from the start page.
#[tokio::test]
async fn the_root_sitemap_link_is_used_without_fetching_the_root_again() {
    init();
    let (proxy, hits) = start_counted_site(sitemap_link_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    let pages = collect(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_each_once(&pages.await.unwrap(), &["/", "/s"]);
    assert_fetched_once(&hits, &["/", "/maps/site.xml", "/s"]);
}

#[cfg(feature = "cache")]
fn permanent_redirect_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into()]),
        "/a" => (301, Some("/c".to_string()), String::new()),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// With the HTTP cache on, a cacheable redirect the crawl stopped at is not
/// kept, so the next crawl hands it to the crawl loop again instead of
/// sending the bare redirect.
#[cfg(feature = "cache")]
#[tokio::test]
async fn a_cached_crawl_never_sends_a_stopped_redirect() {
    init();
    let (proxy, _) = start_counted_site(permanent_redirect_site);
    let namespace = format!(
        "dup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    for round in 0..2 {
        let mut website = website(&format!("{HOST}/"), &proxy);
        website
            .with_ignore_sitemap(true)
            .with_caching(true)
            .with_cache_namespace(Some(namespace.clone()));
        let pages = collect_pages(&mut website);

        bounded(website.crawl_raw()).await;
        website.unsubscribe();

        let pages = pages.await.unwrap();
        assert!(
            pages.iter().all(|(_, _, status)| *status == 200),
            "round {round} sent a redirect: {pages:?}"
        );
        assert_reached(&pages, "/a", "/c");
    }
}

fn wide_redirect_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&mesh(50)),
        p if p.starts_with("/p") && p.ends_with('/') => html(&[]),
        p if p.starts_with("/p") => (301, Some(format!("{p}/")), String::new()),
        _ => not_found(),
    }
}

/// When the page limit stops the crawl, the links it already charged still
/// get their redirect targets fetched: the crawl delivers as many pages as
/// the limit allows, each reached once.
#[tokio::test]
async fn the_page_limit_keeps_the_redirects_it_charged() {
    init();
    let (proxy, hits) = start_counted_site(wide_redirect_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true).with_limit(10);
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let pages = pages.await.unwrap();
    assert_eq!(pages.len(), 10, "{pages:?}");
    let counts = hits.lock().unwrap().clone();
    let mut targets = 0;
    for i in 0..50 {
        let origin = counts.get(&format!("/p{i}")).copied().unwrap_or_default();
        let target = counts.get(&format!("/p{i}/")).copied().unwrap_or_default();
        assert!(origin <= 1 && target == origin, "/p{i}: {counts:?}");
        targets += target;
        if target == 1 {
            assert_reached(&pages, &format!("/p{i}"), &format!("/p{i}/"));
        }
    }
    assert_eq!(targets, 9, "{counts:?}");
}

fn redirect_with_body_site(path: &str, _: usize) -> Reply {
    match path {
        "/" => html(&["/a".into()]),
        "/a" => (
            301,
            Some("/c".to_string()),
            "<html><body>Moved to /c</body></html>".to_string(),
        ),
        "/c" => html(&[]),
        _ => not_found(),
    }
}

/// A redirect the crawl stopped at is a finished fetch, even when it has a
/// body: it is not retried.
#[tokio::test]
async fn a_stopped_redirect_with_a_body_is_not_retried() {
    init();
    let (proxy, hits) = start_counted_site(redirect_with_body_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true).with_retry(3);
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    assert_reached(&pages.await.unwrap(), "/a", "/c");
    assert_fetched_once(&hits, &["/", "/a", "/c"]);
}

fn self_redirect_site(path: &str, before: usize) -> Reply {
    match path {
        "/" => html(&["/a".into()]),
        // Sets a cookie on the first visit and sends the client back.
        "/a" if before == 0 => redirect("/a"),
        "/a" => html(&[]),
        _ => not_found(),
    }
}

/// A page that redirects to itself is followed within the fetch, as
/// before, instead of being dropped as visited.
#[tokio::test]
async fn a_redirect_to_itself_is_followed() {
    init();
    let (proxy, hits) = start_counted_site(self_redirect_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_ignore_sitemap(true);
    let pages = collect_pages(&mut website);

    bounded(website.crawl_raw()).await;
    website.unsubscribe();

    let pages = pages.await.unwrap();
    assert!(
        pages
            .iter()
            .any(|(url, _, status)| *url == format!("{HOST}/a") && *status == 200),
        "{pages:?}"
    );
    assert_eq!(hits_of(&hits, "/a"), 2);
}

fn busy_root_site(path: &str, before: usize) -> Reply {
    match path {
        "/" if before == 0 => (503, None, "<html><body>busy</body></html>".to_string()),
        "/" => html(&[]),
        _ => not_found(),
    }
}

/// A start page given without its trailing slash that answers 503 releases
/// every spelling it stored, so a sibling starting at the other spelling
/// fetches it.
#[tokio::test]
async fn a_released_start_url_frees_each_spelling() {
    init();
    let (proxy, hits) = start_counted_site(busy_root_site);
    let (mut websites, db_path) = shared_websites(&["", "/"], &proxy).await;
    let mut sibling = websites.pop().unwrap();
    let mut first = websites.pop().unwrap();
    first.with_retry(0);
    sibling.with_retry(0);
    let pages = collect_pages(&mut sibling);

    bounded(first.crawl_raw()).await;
    bounded(sibling.crawl_raw()).await;
    sibling.unsubscribe();
    let _ = std::fs::remove_file(db_path);

    let pages = pages.await.unwrap();
    assert!(
        pages.iter().any(|(_, _, status)| *status == 200),
        "the sibling never fetched the start page: {pages:?}"
    );
    assert_eq!(hits_of(&hits, "/"), 2);
}

fn busy_root_sitemap_site(path: &str, before: usize) -> Reply {
    match path {
        "/" if before == 0 => (503, None, "<html><body>busy</body></html>".to_string()),
        "/" => sitemap_link_site("/", 0),
        "/maps/site.xml" => sitemap(&["/s"]),
        "/s" => html(&[]),
        _ => not_found(),
    }
}

/// A root start page that failed does not say whether the root names a
/// sitemap, so the sitemap pass still fetches the root to look.
#[tokio::test]
async fn a_failed_root_start_page_still_finds_the_sitemap_link() {
    init();
    let (proxy, hits) = start_counted_site(busy_root_sitemap_site);
    let mut website = website(&format!("{HOST}/"), &proxy);
    website.with_retry(0);

    bounded(website.crawl_raw()).await;

    assert_fetched_once(&hits, &["/maps/site.xml", "/s"]);
}
