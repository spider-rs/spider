<p align="center">
  <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=hero">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/spider-rs/spider/main/assets/hero-dark.svg">
      <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/hero-light.svg" alt="Spider. A web crawler and scraper in Rust. The engine behind Spider Cloud." width="820">
    </picture>
  </a>
</p>

<p align="center">
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/v/spider.svg" alt="Crates.io version"></a>
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/d/spider.svg?label=downloads" alt="Crates.io downloads"></a>
  <a href="https://docs.rs/spider"><img src="https://docs.rs/spider/badge.svg" alt="Documentation"></a>
  <a href="https://github.com/spider-rs/spider/actions/workflows/rust.yml"><img src="https://github.com/spider-rs/spider/actions/workflows/rust.yml/badge.svg" alt="Build status"></a>
</p>

<p align="center">
  <a href="https://docs.rs/spider">Docs</a> ·
  <a href="https://github.com/spider-rs/spider/tree/main/examples">Examples</a> ·
  <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=nav">Spider Cloud</a> ·
  <a href="https://discord.spider.cloud">Discord</a>
</p>

<p align="center">
  <a href="https://github.com/spider-rs/spider/blob/main/benches/BENCHMARKS.md">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/spider-rs/spider/main/assets/proof-dark.svg">
      <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/proof-light.svg" alt="This crate: over 30,000 pages a second on a local crawl. Spider Cloud: 99.9% of 1,000 URLs returned, 45 ms to first result." width="820">
    </picture>
  </a>
</p>

<p align="center"><sub>The crate crawled 10,000 pages on loopback in 0.28 s, and 100,000 in 3.9 s, on an Apple M1 Max. <a href="https://github.com/spider-rs/spider/blob/main/benches/BENCHMARKS.md">Run it yourself.</a> Spider Cloud figures are from a 1,000 URL run on February 11, 2026, <a href="https://spider.cloud/benchmarks/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=proof-caption">with its method</a>.</sub></p>

## Quickstart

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

## Scale it on Spider Cloud

A crawl outgrows one machine when it needs proxies and a fleet of browsers. Spider Cloud runs both, and moving to it takes one feature flag and a config.

```toml
[dependencies]
spider = { version = "2", features = ["spider_cloud"] }
```

```rust
use spider::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};

let cloud = SpiderCloudConfig::new("YOUR_API_KEY")
    .with_mode(SpiderCloudMode::Smart)
    .with_return_format(SpiderCloudReturnFormat::Markdown);

let mut website = Website::new("https://example.com")
    .with_spider_cloud_config(cloud)
    .build()
    .unwrap();
```

`Smart` mode sends each request through Spider's proxies. When that fetch fails, it hands the page to the scrape API, which can render it in a browser. Pages come back as markdown, ready for a model or a vector store.

[**Get an API key**](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=cta) · No card required.

## What runs where

| | The crate, on your machine | Spider Cloud |
|---|---|---|
| Crawl, follow links, stream pages | Yes | Yes, same engine |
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

## Learn more

- [73 runnable examples](https://github.com/spider-rs/spider/tree/main/examples)
- [API docs](https://docs.rs/spider) on docs.rs
- [Guides](https://spider.cloud/guides/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-guides) for recipes and integrations
- [Web scraper](https://spider.cloud/web-scraper/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-scraper) to try one page in the browser with no account
- [Discord](https://discord.spider.cloud) for questions, and [issues](https://github.com/spider-rs/spider/issues) for bugs

## Contributing

Pull requests are welcome. [`CONTRIBUTING.md`](https://github.com/spider-rs/spider/blob/main/CONTRIBUTING.md) covers setup and tests.

## License

[MIT](https://github.com/spider-rs/spider/blob/main/LICENSE)
