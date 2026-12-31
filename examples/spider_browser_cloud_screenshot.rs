//! Screenshot pages in a remote browser. Nothing to install: the browser runs on
//! Spider Cloud and the PNG files land in `./storage/` on your machine.
//!
//! ```bash
//! SPIDER_CLOUD_API_KEY=your-key cargo run --example spider_browser_cloud_screenshot --features="spider/sync spider/chrome spider/spider_cloud"
//! ```
//!
//! Set `SPIDER_BROWSER_COUNTRY=gb` to open the pages from another country.

extern crate spider;

use std::path::PathBuf;

use spider::configuration::{CaptureScreenshotFormat, SpiderBrowserConfig};
use spider::tokio;
use spider::utils::create_output_path;
use spider::website::Website;

#[tokio::main]
async fn main() {
    let api_key = std::env::var("SPIDER_CLOUD_API_KEY").expect("set SPIDER_CLOUD_API_KEY");
    let country = std::env::var("SPIDER_BROWSER_COUNTRY").unwrap_or_else(|_| "us".into());

    let browser = SpiderBrowserConfig::new(api_key.trim()).with_country(country);

    let mut website = Website::new("https://choosealicense.com")
        .with_limit(3)
        .with_spider_browser_config(browser)
        .build()
        .unwrap();

    website.configuration.request_timeout = Some(std::time::Duration::from_secs(60));

    let mut rx = website.subscribe(16);
    let mut guard = website.subscribe_guard().unwrap();

    let printer = tokio::spawn(async move {
        while let Ok(mut page) = rx.recv().await {
            let path =
                create_output_path(&PathBuf::from("./storage/"), page.get_url(), ".png").await;

            let bytes = page
                .screenshot(
                    true,
                    true,
                    CaptureScreenshotFormat::Png,
                    Some(75),
                    Some(&path),
                    None,
                )
                .await;

            if bytes.is_empty() {
                println!("no screenshot for {}", page.get_url());
            } else {
                println!("{} -> {} ({} bytes)", page.get_url(), path, bytes.len());
            }

            page.close_page().await;
            guard.inc();
        }
    });

    website.crawl().await;
    website.unsubscribe();
    let _ = printer.await;
}
