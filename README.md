<p align="center">
  <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/spider-mark.svg" width="64" height="64" alt="Spider">
</p>

<h1 align="center">Spider</h1>

<p align="center">Crawl and scrape the web from Rust, on Spider Cloud or your own machine.</p>

<p align="center">
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/v/spider.svg" alt="Crates.io version"></a>
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/d/spider.svg?label=downloads" alt="Crates.io downloads"></a>
  <a href="https://docs.rs/spider"><img src="https://docs.rs/spider/badge.svg" alt="Documentation"></a>
  <a href="https://github.com/spider-rs/spider/actions/workflows/rust.yml"><img src="https://github.com/spider-rs/spider/actions/workflows/rust.yml/badge.svg" alt="Build status"></a>
</p>

<p align="center">
  <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=nav">Spider Cloud</a> ·
  <a href="https://docs.rs/spider">Docs</a> ·
  <a href="https://github.com/spider-rs/spider/tree/main/examples">Examples</a> ·
  <a href="https://discord.spider.cloud">Discord</a>
</p>

Give Spider a URL and it crawls the site, handing you each page as it lands. With [Spider Cloud](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=intro), requests go out through Spider's proxies, with exits in 199+ countries, and Spider runs the browsers for pages that need them. You write Rust and get markdown back.

You can also [run the crawler on your own machine](#run-it-locally), free and without an API key.

## Quickstart

[**Get an API key**](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=cta), no card required, then add the crate:

```sh
cargo add spider --features spider_cloud
```

```rust
use spider::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::new("YOUR_API_KEY")
        .with_mode(SpiderCloudMode::Smart)
        .with_return_format(SpiderCloudReturnFormat::Markdown);

    let mut website = Website::new("https://example.com")
        .with_limit(10)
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

`Smart` mode sends each request through Spider's proxies. When that fetch fails, it hands the page to the scrape API, which can render it in a browser. Pages come back as markdown, ready for a model or a vector store.

## Run it locally

Local crawls are free, MIT licensed and need no API key. The crate fetches over plain HTTP, and with the `chrome` feature it renders pages that need JavaScript in headless Chrome. On an Apple M1 Max it crawled 100,000 pages over loopback in 3.9 seconds. The [benchmark](https://github.com/spider-rs/spider/blob/main/benches/BENCHMARKS.md) has the setup.

```sh
cargo add spider
```

```rust
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let mut website = Website::new("https://example.com");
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

Spider finds the links, fetches them concurrently and hands you each page the moment it lands. It stops when the site runs out or a limit you set is reached.

## What runs where

| | The crate, on your machine | Spider Cloud |
|---|---|---|
| Crawl, follow links, stream pages | Yes | Yes |
| Pages that need JavaScript | Your own Chrome, with the `chrome` feature | Browsers run on Spider's side |
| Proxies | Bring your own | In every request, exits in 199+ countries |
| Scale | One machine, or your own `spider_worker` hosts | Managed, nothing to run |
| Price | Free, MIT licensed | Pay as you go, with cost set by the site and its tier. Unlimited from $40 a month. |

The [open source and cloud comparison](https://spider.cloud/open-source-vs-cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=table) has the measured difference, and [pricing](https://spider.cloud/pricing/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=table-pricing) has the rates.

## Install

| You want | Run |
|---|---|
| Rust library | `cargo add spider` |
| Command-line tool | `cargo install spider_cli` |
| Node.js package | `npm i @spider-rs/spider-rs` |
| Python package | `pip install spider_rs` |
| MCP server | `cargo install spider_mcp` |

## What it does

- **HTTP first, Chrome when a page needs it.** With the `smart` feature, `crawl_smart()` fetches over plain HTTP and opens Chrome only for pages that build their content with JavaScript. See [`smart.rs`](https://github.com/spider-rs/spider/blob/main/examples/smart.rs).
- **Streaming.** `subscribe()` delivers each page as it is fetched, on both the HTTP and the Chrome path. See [`subscribe.rs`](https://github.com/spider-rs/spider/blob/main/examples/subscribe.rs).
- **Limits you set.** Page count, depth, a budget per path, delay, concurrency, retries, robots.txt, and allow and deny lists that take regex patterns with the `regex` feature.
- **Scheduled and cached crawls.** Cron schedules, HTTP caching to disk or memory, sitemap discovery and WARC 1.1 output.
- **More than one machine.** The `decentralized` feature moves fetching to `spider_worker` processes on other hosts.
- **Chrome control.** Screenshots, request interception, ad blocking and remote Chrome over `CHROME_URL`.
- **Your own proxies.** `with_proxies` takes a list of proxy URLs for local crawls, with SOCKS5 under the `socks` feature.

```rust
let mut website = Website::new("https://example.com")
    .with_limit(500)                        // stop after 500 pages
    .with_depth(10)                         // how far to follow links
    .with_concurrency_limit(Some(50))       // requests in flight
    .with_delay(250)                        // pause between requests, in ms
    .with_respect_robots_txt(true)
    .build()
    .unwrap();
```

Every option is in the [`Configuration` docs](https://docs.rs/spider/latest/spider/configuration/struct.Configuration.html), and every feature flag is in the [features reference](https://github.com/spider-rs/spider/blob/main/docs/features.md).

## For AI agents

Spider Cloud hosts an MCP server at `https://mcp.spider.cloud/mcp`. It signs in with OAuth on the first tool call. To run an MCP server on your own machine, install the `spider_mcp` crate. Coding agents working in this repository start at [`AGENTS.md`](https://github.com/spider-rs/spider/blob/main/AGENTS.md).

## Built with Spider

- [Crawlmoth](https://crawlmoth.com/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=built-with-crawlmoth): a desktop website crawler and SEO audit app.

## Learn more

- [73 runnable examples](https://github.com/spider-rs/spider/tree/main/examples)
- [API docs](https://docs.rs/spider) on docs.rs
- [Guides](https://spider.cloud/guides/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-guides) for recipes and integrations
- [Web scraper](https://spider.cloud/web-scraper/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-scraper) to try one page in the browser with no account
- [Discord](https://discord.spider.cloud) for questions, and [issues](https://github.com/spider-rs/spider/issues) for bugs

## Contributing

Bug reports, fixes and new features are welcome. [`CONTRIBUTING.md`](https://github.com/spider-rs/spider/blob/main/CONTRIBUTING.md) covers setup and tests.

## License

[MIT](https://github.com/spider-rs/spider/blob/main/LICENSE)
