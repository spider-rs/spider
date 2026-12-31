//! Search the web, then read the top results as markdown. One key covers the
//! search and the page fetches.
//!
//! ```bash
//! SPIDER_CLOUD_API_KEY=your-key cargo run --example spider_cloud_search --features="spider/sync spider/spider_cloud spider/search_spider_cloud" -- "rust async runtime"
//! ```

extern crate spider;

use spider::configuration::{SpiderCloudConfig, SpiderCloudReturnFormat};
use spider::features::search_providers::{SearchOptions, SearchProvider, SpiderCloudProvider};
use spider::tokio;
use spider::website::Website;

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::from_env()
        .expect("set SPIDER_CLOUD_API_KEY")
        .with_return_format(SpiderCloudReturnFormat::Markdown);

    let query = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "rust async runtime".into());

    let provider = SpiderCloudProvider::new(cloud.api_key.clone());

    let results = match provider
        .search(&query, &SearchOptions::new().with_limit(3), None)
        .await
    {
        Ok(results) => results,
        Err(err) => {
            eprintln!("search failed: {err}");
            return;
        }
    };

    for result in results.results.iter() {
        println!("{}. {} {}", result.position, result.title, result.url);

        // One page per result: the limit keeps the crawl on the result itself.
        let mut website = Website::new(&result.url)
            .with_limit(1)
            .with_spider_cloud_config(cloud.clone())
            .build()
            .unwrap();

        let mut rx = website.subscribe(4);

        let printer = tokio::spawn(async move {
            while let Ok(page) = rx.recv().await {
                let markdown = page.get_content();
                let preview: String = markdown.chars().take(300).collect();

                println!(
                    "[{}] {} bytes\n{}\n",
                    page.status_code,
                    markdown.len(),
                    preview
                );
            }
        });

        website.crawl().await;
        website.unsubscribe();
        let _ = printer.await;
    }
}
