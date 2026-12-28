//! Offline tests for the Spider Cloud modes. Local servers stand in for the
//! site, the proxy and the API, and count what each one receives.

#![cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]

use spider::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};
use spider::page::Page;
use spider::website::Website;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One request a server received.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    auth: String,
    body: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// Serve HTTP on a local port and record each request.
async fn serve<F>(respond: F) -> (String, Log)
where
    F: Fn(&Seen) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Default::default();
    let seen = log.clone();
    let respond = Arc::new(respond);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (seen, respond) = (seen.clone(), respond.clone());
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let header = |name: &str| {
                    head.lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.trim().to_string())
                        .unwrap_or_default()
                };
                let length: usize = header("content-length").parse().unwrap_or(0);
                while raw.len() < head_end + length {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                }
                let request = Seen {
                    path: head.split_whitespace().nth(1).unwrap_or("").to_string(),
                    auth: header("authorization") + &header("proxy-authorization"),
                    body: String::from_utf8_lossy(&raw[head_end..]).to_string(),
                };
                let (status, kind, body) = respond(&request);
                seen.lock().unwrap().push(request);
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });

    (url, log)
}

const HTML: &str = "text/html; charset=utf-8";

/// The start page links to `/child`. Every other page is a leaf.
fn site_page(url: &str) -> String {
    if url.ends_with("/child") {
        "<html><body><h1>Child</h1><p>leaf</p></body></html>".into()
    } else {
        "<html><body><h1>Seed</h1><a href=\"/child\">next</a></body></html>".into()
    }
}

fn target_of(api_request: &Seen) -> String {
    let body: serde_json::Value = serde_json::from_str(&api_request.body).unwrap();
    body["url"].as_str().unwrap().to_string()
}

/// An API that returns the page for the URL it is asked for.
fn api_page(request: &Seen) -> (u16, &'static str, String) {
    let url = target_of(request);
    let body = serde_json::json!([{
        "content": site_page(&url), "status": 200, "error": null, "url": url,
    }]);
    (200, "application/json", body.to_string())
}

struct Run {
    site: Log,
    proxy: Log,
    api: Log,
    pages: Vec<Page>,
    website: Website,
}

impl Run {
    fn page(&self, end: &str) -> &Page {
        self.pages
            .iter()
            .find(|p| p.get_url().ends_with(end))
            .unwrap_or_else(|| panic!("no page ending in {end}"))
    }
}

fn paths(log: &Log) -> Vec<String> {
    log.lock().unwrap().iter().map(|r| r.path.clone()).collect()
}

/// Crawl the stub site with `config` applied to the cloud settings.
async fn run<P, A>(
    mode: SpiderCloudMode,
    limit: u32,
    config: impl FnOnce(SpiderCloudConfig) -> SpiderCloudConfig,
    proxy: P,
    api: A,
) -> Run
where
    P: Fn(&Seen) -> (u16, &'static str, String) + Send + Sync + 'static,
    A: Fn(&Seen) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let (site_url, site) = serve(|r| (200, HTML, site_page(&r.path))).await;
    let (proxy_url, proxy) = serve(proxy).await;
    let (api_url, api) = serve(api).await;

    let cloud = config(
        SpiderCloudConfig::new("test-key")
            .with_mode(mode)
            .with_api_url(api_url)
            .with_proxy_url(proxy_url),
    );
    let mut website = Website::new(&format!("{site_url}/"));
    website
        .with_respect_robots_txt(false)
        .with_limit(limit)
        .with_spider_cloud_config(cloud);

    let mut rx = website.subscribe(16);
    let pages = tokio::spawn(async move {
        let mut pages = Vec::new();
        while let Ok(page) = rx.recv().await {
            pages.push(page);
        }
        pages
    });
    website.crawl().await;
    website.unsubscribe();

    Run {
        site,
        proxy,
        api,
        pages: pages.await.unwrap(),
        website,
    }
}

fn proxy_ok(r: &Seen) -> (u16, &'static str, String) {
    (200, HTML, site_page(&r.path))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_mode_sends_every_page_to_the_api() {
    let run = run(SpiderCloudMode::Api, 10, |c| c, proxy_ok, api_page).await;

    assert_eq!(paths(&run.site), Vec::<String>::new(), "direct requests");
    assert_eq!(paths(&run.proxy), Vec::<String>::new(), "proxied pages");
    assert_eq!(paths(&run.api), ["/crawl", "/crawl"]);
    for request in run.api.lock().unwrap().iter() {
        assert_eq!(request.auth, "Bearer test-key");
        assert!(request.body.contains("\"limit\":1"), "{}", request.body);
    }
    assert_eq!(run.pages.len(), 2);
    assert!(run.page("/child").get_content().contains("<h1>Child</h1>"));
    assert!(run.website.get_spider_cloud_error().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_mode_returns_markdown_and_still_follows_links() {
    let run = run(
        SpiderCloudMode::Api,
        10,
        |c| c.with_return_format(SpiderCloudReturnFormat::Markdown),
        proxy_ok,
        api_page,
    )
    .await;

    assert_eq!(run.pages.len(), 2);
    let child = run.page("/child").get_content();
    assert!(child.contains("# Child") && !child.contains('<'), "{child}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smart_mode_uses_the_api_only_for_a_blocked_page() {
    let run = run(
        SpiderCloudMode::Smart,
        10,
        |c| c.with_return_format(SpiderCloudReturnFormat::Markdown),
        |r| {
            if r.path.ends_with("/child") {
                (403, HTML, "<html><body>denied</body></html>".into())
            } else {
                proxy_ok(r)
            }
        },
        api_page,
    )
    .await;

    assert_eq!(paths(&run.site), Vec::<String>::new(), "direct requests");
    assert_eq!(paths(&run.proxy).len(), 2, "both pages try the proxy");
    assert_eq!(paths(&run.api), ["/scrape"]);
    assert!(target_of(&run.api.lock().unwrap()[0]).ends_with("/child"));

    let child = run.page("/child");
    assert_eq!(child.status_code.as_u16(), 200);
    assert!(child.get_content().contains("# Child"));
    let seed = run.pages.iter().find(|p| !p.get_url().ends_with("/child"));
    assert!(seed.unwrap().get_content().contains("# Seed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_mode_never_calls_the_api() {
    let run = run(
        SpiderCloudMode::Proxy,
        10,
        |c| c,
        |r| (403, HTML, site_page(&r.path)),
        api_page,
    )
    .await;

    // Built with `chrome`, this mode drives a browser that is not proxied.
    if cfg!(not(feature = "chrome")) {
        assert_eq!(paths(&run.site), Vec::<String>::new(), "direct requests");
        assert!(!run.proxy.lock().unwrap().is_empty());
    }
    assert_eq!(paths(&run.api), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_formats_are_kept_side_by_side() {
    let run = run(
        SpiderCloudMode::Api,
        1,
        |c| {
            c.with_return_formats(vec![
                SpiderCloudReturnFormat::Text,
                SpiderCloudReturnFormat::Raw,
            ])
        },
        proxy_ok,
        api_page,
    )
    .await;

    let page = &run.pages[0];
    assert_eq!(page.get_content(), "Seed\nnext");
    assert_eq!(page.get_content_for("text").unwrap(), "Seed\nnext");
    assert!(page.get_content_for("raw").unwrap().contains("<h1>Seed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_account_stops_the_crawl() {
    for status in [401u16, 402] {
        let run = run(
            SpiderCloudMode::Api,
            10,
            |c| c,
            proxy_ok,
            move |_| (status, "application/json", r#"{"error":"no"}"#.into()),
        )
        .await;

        assert_eq!(paths(&run.api).len(), 1, "one call, then stop");
        assert_eq!(paths(&run.site), Vec::<String>::new());
        let err = run.website.get_spider_cloud_error().expect("an error");
        assert_eq!((err.status, err.message.as_str()), (status, "no"));
        for page in &run.pages {
            assert!(!page.get_content().contains("error"), "error as content");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_limit_caps_api_calls() {
    let run = run(SpiderCloudMode::Api, 1, |c| c, proxy_ok, api_page).await;
    assert_eq!(paths(&run.api).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crawl_with_no_cloud_settings_stays_local() {
    std::env::set_var("SPIDER_CLOUD_API_KEY", "test-key");
    let (site_url, site) = serve(|r| (200, HTML, site_page(&r.path))).await;
    let mut website = Website::new(&format!("{site_url}/"));
    website.with_respect_robots_txt(false).with_limit(10);
    website.crawl_raw().await;

    assert_eq!(paths(&site).len(), 2);
    assert!(website.fetch_engine.is_none());
}

#[test]
fn options_are_checked_before_a_crawl() {
    use spider::configuration::SpiderCloudConfigError as E;

    let ok = SpiderCloudConfig::from_options(Some(" key "), None, Some("markdown")).unwrap();
    assert_eq!(ok.api_key, "key");
    assert_eq!(ok.mode, SpiderCloudMode::Smart);
    assert_eq!(ok.return_format, SpiderCloudReturnFormat::Markdown);

    let err = |key, mode, format| SpiderCloudConfig::from_options(key, mode, format).unwrap_err();
    assert_eq!(err(Some("YOUR_API_KEY"), None, None), E::MissingApiKey);
    assert_eq!(err(Some(""), None, None), E::MissingApiKey);
    assert_eq!(
        err(Some("k"), Some("fast"), None),
        E::UnknownMode("fast".into())
    );
    assert_eq!(
        err(Some("k"), None, Some("pdf")),
        E::UnknownReturnFormat("pdf".into())
    );
    assert_eq!(
        err(Some("k"), Some("proxy"), Some("text")),
        E::ProxyReturnFormat
    );
}

/// A crawl dropped part way must not leave the next one without the cloud.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_crawl_does_not_turn_the_cloud_off() {
    let (site_url, site) = serve(|r| (200, HTML, site_page(&r.path))).await;
    let (api_url, api) = serve(api_page).await;
    // Accepts connections and never answers.
    let stuck = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stuck_url = format!("http://{}", stuck.local_addr().unwrap());
    let cloud = |url: String| {
        SpiderCloudConfig::new("test-key")
            .with_mode(SpiderCloudMode::Api)
            .with_api_url(url)
    };

    let mut website = Website::new(&format!("{site_url}/"));
    website
        .with_respect_robots_txt(false)
        .with_limit(10)
        .with_spider_cloud_config(cloud(stuck_url));
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(1), website.crawl()).await;
    assert!(cancelled.is_err(), "the crawl should still be waiting");

    website.with_spider_cloud_config(cloud(api_url));
    website.crawl().await;

    assert_eq!(paths(&site), Vec::<String>::new(), "direct requests");
    assert_eq!(paths(&api), ["/crawl", "/crawl"]);
}

/// A client from an earlier local crawl must not be used once the cloud is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_cloud_on_replaces_the_local_client() {
    let (site_url, site) = serve(|r| (200, HTML, site_page(&r.path))).await;
    let (proxy_url, proxy) = serve(proxy_ok).await;
    let (api_url, _api) = serve(api_page).await;

    let mut website = Website::new(&format!("{site_url}/"));
    website.with_respect_robots_txt(false).with_limit(10);
    website.crawl_raw().await;
    let local = paths(&site).len();
    assert_eq!(local, 2);

    website.with_spider_cloud_config(
        SpiderCloudConfig::new("test-key")
            .with_mode(SpiderCloudMode::Smart)
            .with_api_url(api_url)
            .with_proxy_url(proxy_url),
    );
    website.crawl_raw().await;

    assert_eq!(paths(&site).len(), local, "direct requests");
    assert!(!paths(&proxy).is_empty());
}

/// A key that cannot be sent must stop the crawl, not turn the proxy off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unusable_key_never_crawls_from_this_machine() {
    assert_eq!(SpiderCloudConfig::new(" key\n").api_key, "key");

    for mode in [SpiderCloudMode::Smart, SpiderCloudMode::Api] {
        let run = run(
            mode,
            10,
            |mut c| {
                c.api_key = "bad\nkey".into();
                c
            },
            proxy_ok,
            api_page,
        )
        .await;
        assert_eq!(paths(&run.site), Vec::<String>::new(), "direct requests");
        assert_eq!(paths(&run.api), Vec::<String>::new());
        assert!(run.website.get_spider_cloud_error().is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_by_the_proxy_is_not_page_content() {
    for status in [401u16, 402, 407] {
        let run = run(
            SpiderCloudMode::Smart,
            10,
            |c| c,
            move |_| (status, "application/json", r#"{"error":"proxy"}"#.into()),
            |_| (402, "application/json", r#"{"error":"no credits"}"#.into()),
        )
        .await;
        assert_eq!(paths(&run.api).len(), 1);
        let err = run.website.get_spider_cloud_error().expect("an error");
        assert_eq!(err.status, 402);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extra_parameters_cannot_ask_for_more_pages() {
    let extra = [("limit", 50.into()), ("return_format", "text".into())]
        .map(|(k, v): (&str, serde_json::Value)| (k.to_string(), v));
    let run = run(
        SpiderCloudMode::Api,
        10,
        |mut c| {
            c.extra_params = Some(extra.into_iter().collect());
            c
        },
        proxy_ok,
        api_page,
    )
    .await;

    assert_eq!(paths(&run.api).len(), 2);
    for request in run.api.lock().unwrap().iter() {
        assert!(request.body.contains("\"limit\":1"), "{}", request.body);
        assert!(request.body.contains("\"raw\""), "{}", request.body);
    }
}

/// A slow page must not be requested, and paid for, twice.
#[cfg(feature = "hedge")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_page_is_paid_for_once() {
    use std::time::Duration;

    let (site_url, site) = serve(|r| (200, HTML, site_page(&r.path))).await;
    let (proxy_url, _proxy) = serve(proxy_ok).await;
    let (api_url, api) = serve(|r| {
        tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(400)));
        api_page(r)
    })
    .await;

    let mut website = Website::new(&format!("{site_url}/"));
    website
        .with_respect_robots_txt(false)
        .with_limit(10)
        .with_proxies(Some(vec![proxy_url.clone(), proxy_url.clone()]))
        .with_hedge(spider::utils::hedge::HedgeConfig {
            delay: Duration::from_millis(50),
            ..Default::default()
        })
        .with_spider_cloud_config(
            SpiderCloudConfig::new("test-key")
                .with_mode(SpiderCloudMode::Api)
                .with_api_url(api_url)
                .with_proxy_url(proxy_url),
        );
    website.crawl().await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert_eq!(paths(&site), Vec::<String>::new(), "direct requests");
    assert_eq!(paths(&api), ["/crawl", "/crawl"]);
}
