//! Fetch every page through the Spider Cloud API and keep two formats of each:
//! markdown for a model, and the original HTML.
//!
//! ```bash
//! SPIDER_CLOUD_API_KEY=your-key cargo run --example spider_cloud_api --features="spider/sync spider/spider_cloud"
//! ```

extern crate spider;

use spider::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};
use spider::tokio;
use spider::website::Website;

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::from_env()
        .expect("set SPIDER_CLOUD_API_KEY")
        .with_mode(SpiderCloudMode::Api)
        .with_return_formats(vec![
            SpiderCloudReturnFormat::Markdown,
            SpiderCloudReturnFormat::Raw,
        ]);

    let mut website = Website::new("https://choosealicense.com")
        .with_limit(5)
        .with_spider_cloud_config(cloud)
        .build()
        .unwrap();

    let mut rx = website.subscribe(16);

    let printer = tokio::spawn(async move {
        while let Ok(page) = rx.recv().await {
            let markdown = page.get_content_for("markdown").unwrap_or_default();
            let html = page.get_content_for("raw").unwrap_or_default();

            println!(
                "[{}] {} markdown {} bytes, html {} bytes",
                page.status_code,
                page.get_url(),
                markdown.len(),
                html.len()
            );
        }
    });

    website.crawl().await;
    website.unsubscribe();
    let _ = printer.await;
}
