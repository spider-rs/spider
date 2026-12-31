//! Crawl through Spider's proxies. Your machine still makes each request and
//! follows the links, and every request leaves through a Spider Cloud proxy.
//!
//! ```bash
//! SPIDER_CLOUD_API_KEY=your-key cargo run --example spider_cloud_proxy --features="spider/sync spider/spider_cloud"
//! ```

extern crate spider;

use spider::configuration::{SpiderCloudConfig, SpiderCloudMode};
use spider::tokio;
use spider::website::Website;

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::from_env()
        .expect("set SPIDER_CLOUD_API_KEY")
        .with_mode(SpiderCloudMode::Proxy);

    let mut website = Website::new("https://choosealicense.com")
        .with_limit(10)
        .with_spider_cloud_config(cloud)
        .build()
        .unwrap();

    let mut rx = website.subscribe(16);

    let printer = tokio::spawn(async move {
        while let Ok(page) = rx.recv().await {
            println!(
                "[{}] {} {} bytes",
                page.status_code,
                page.get_url(),
                page.get_html_bytes_u8().len()
            );
        }
    });

    website.crawl().await;
    website.unsubscribe();
    let _ = printer.await;
}
