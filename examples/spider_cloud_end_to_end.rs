//! A whole site saved as markdown files, with no proxy or browser of your own.
//! Each request goes through Spider's proxies, and a page that a site blocks
//! goes to the scrape API, which can render it in a browser.
//!
//! The files land in `./storage/`.
//!
//! ```bash
//! SPIDER_CLOUD_API_KEY=your-key cargo run --example spider_cloud_end_to_end --features="spider/sync spider/spider_cloud"
//! ```

extern crate spider;

use std::path::PathBuf;

use spider::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};
use spider::tokio;
use spider::utils::create_output_path;
use spider::website::Website;

#[tokio::main]
async fn main() {
    let cloud = match SpiderCloudConfig::from_env() {
        Ok(cloud) => cloud
            .with_mode(SpiderCloudMode::Smart)
            .with_return_format(SpiderCloudReturnFormat::Markdown),
        Err(err) => {
            eprintln!("{err}. Get a key at https://spider.cloud");
            return;
        }
    };

    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://choosealicense.com".into());

    let mut website = Website::new(&url)
        .with_limit(25)
        .with_spider_cloud_config(cloud)
        .build()
        .unwrap();

    let mut rx = website.subscribe(16);

    let writer = tokio::spawn(async move {
        let mut saved = 0usize;

        while let Ok(page) = rx.recv().await {
            let markdown = page.get_content();

            if markdown.is_empty() {
                println!("[{}] {} had no content", page.status_code, page.get_url());
                continue;
            }

            let path =
                create_output_path(&PathBuf::from("./storage/"), page.get_url(), ".md").await;

            match tokio::fs::write(&path, markdown).await {
                Ok(_) => {
                    saved += 1;
                    println!("[{}] {} -> {}", page.status_code, page.get_url(), path);
                }
                Err(err) => eprintln!("could not write {path}: {err}"),
            }
        }

        saved
    });

    website.crawl().await;
    website.unsubscribe();

    let saved = writer.await.unwrap_or_default();

    // A refused key or an account with no credits stops the crawl early.
    if let Some(err) = website.get_spider_cloud_error() {
        eprintln!("Spider Cloud stopped the crawl: {err}");
    }

    println!("saved {saved} pages from {url}");
}
