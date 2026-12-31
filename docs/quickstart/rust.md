# Get started with Rust

```sh
cargo add spider
```

Set `SPIDER_CLOUD_API_KEY` and this crawl runs on [Spider Cloud](../cloud.md). You run no proxies and no browser, and each page comes back as markdown:

```rust
use spider::configuration::SpiderCloudConfig;
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::from_env()
        .expect("set SPIDER_CLOUD_API_KEY")
        .with_return_format("markdown");

    let mut website = Website::new("https://example.com")
        .with_limit(50)
        .with_spider_cloud_config(cloud)
        .build()
        .unwrap();
    let mut rx = website.subscribe(0);

    let printer = tokio::spawn(async move {
        while let Ok(page) = rx.recv().await {
            println!("{}\n{}", page.get_url(), page.get_content());
        }
    });

    website.crawl().await;
    website.unsubscribe();
    let _ = printer.await;
}
```

Leave out the `with_spider_cloud_config` line and the same crawl runs from your machine and needs no key:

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

On your machine, pages that need JavaScript render in your own Chrome with the `chrome` feature. With the same feature, `with_spider_browser_config` renders them in a [remote browser](../cloud.md#remote-browser) instead. [Features and reference](../features.md) lists the other flags.
