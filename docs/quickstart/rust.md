# Get started with Rust

```sh
cargo add spider
```

```rust
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let mut website = Website::new("https://example.com")
        .with_limit(50)
        .build()
        .unwrap();
    let mut rx = website.subscribe(0);

    let printer = tokio::spawn(async move {
        while let Ok(page) = rx.recv().await {
            println!("{}  {}", page.status_code, page.get_url());
        }
    });

    website.crawl().await;
    website.unsubscribe();
    let _ = printer.await;
}
```

`subscribe` delivers each page as it is fetched. Call `scrape` instead of `crawl` to keep the pages and read them with `get_pages`.

To send the same crawl through [Spider Cloud](../cloud.md), set `SPIDER_CLOUD_API_KEY` import `spider::configuration::SpiderCloudConfig` and add one line before `build`:

```rust
.with_spider_cloud_config(SpiderCloudConfig::from_env().unwrap())
```

Pages that need JavaScript render in your own Chrome with the `chrome` feature. [Features and reference](../features.md) lists the other flags.
