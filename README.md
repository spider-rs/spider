<p align="center">
  <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=logo">
    <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/spider-mark.svg" alt="Spider" width="96" height="96">
  </a>
</p>

<h1 align="center">Spider</h1>

<p align="center">A web crawler and scraper in Rust. The engine behind <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=pitch">Spider Cloud</a>.</p>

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
  <a href="https://spider.cloud/benchmarks/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=proof">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/spider-rs/spider/main/assets/proof-dark.svg">
      <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/proof-light.svg" alt="99.9% of 1,000 URLs returned. 74 pages a second. 45 ms to first result on static pages." width="820">
    </picture>
  </a>
</p>

<p align="center"><sub>Spider Cloud, which runs this engine, on a 1,000 URL run of February 11, 2026. <a href="https://spider.cloud/benchmarks/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=proof-caption">Every run has its date and method.</a></sub></p>

## Quickstart

```sh
cargo add spider
```

```rust
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let mut website = Website::new("https://example.com");
    let mut rx = website.subscribe(16);

    tokio::spawn(async move {
        while let Ok(page) = rx.recv().await {
            println!("{}  {}", page.status_code, page.get_url());
        }
    });

    website.crawl().await;
    website.unsubscribe();
}
```

Spider finds the links, fetches them concurrently and hands you each page the moment it lands. It stops when the site runs out or a limit you set is reached.

## Scale it on Spider Cloud

A crawl outgrows one machine when it needs proxies and a fleet of browsers. Spider Cloud runs both, and moving to it takes one feature flag and one line.

```toml
[dependencies]
spider = { version = "2", features = ["spider_cloud"] }
```

```rust
let mut website = Website::new("https://example.com");
website.with_spider_cloud("YOUR_API_KEY");
```

[**Get an API key**](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=cta) · No card required.

## What runs where

| | The crate, on your machine | Spider Cloud |
|---|---|---|
| Crawl, follow links, stream pages | Yes | Yes, same engine |
| Pages that need JavaScript | Your own Chrome, with the `chrome` feature | Browsers run on Spider's side |
| Proxies | Bring your own | In every request, exits in 199+ countries |
| Capacity | Your hardware and network | Spider's |
| Price | MIT licensed | From $0.16 per 1,000 pages, or Unlimited from $40 a month. Cost varies by site. |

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

- **HTTP first, Chrome when a page needs it.** `crawl_smart()` fetches over plain HTTP and opens Chrome only for pages that build their content with JavaScript. See [`smart.rs`](https://github.com/spider-rs/spider/blob/main/examples/smart.rs).
- **Streaming.** `subscribe()` delivers each page as it is fetched, on both the HTTP and the Chrome path. See [`subscribe.rs`](https://github.com/spider-rs/spider/blob/main/examples/subscribe.rs).
- **Limits you set.** Page count, depth, a budget per path, delay, concurrency, robots.txt, and allow and deny lists by regex or glob.
- **Scheduled and cached crawls.** Cron schedules, HTTP caching to disk or memory, sitemap discovery and WARC 1.1 output are feature flags.
- **More than one machine.** The `decentralized` feature moves fetching to `spider_worker` processes on other hosts.
- **Chrome control.** Screenshots, request interception, ad blocking and remote Chrome over `CHROME_URL`.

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

Spider Cloud hosts an MCP server at `https://mcp.spider.cloud/mcp`. It signs in with OAuth on the first tool call. To run one yourself, `cargo install spider_mcp`.

Coding agents working in this repository should read [`AGENTS.md`](https://github.com/spider-rs/spider/blob/main/AGENTS.md). It has the commands, the crate layout and the patterns that compile.

## Learn more

- [73 runnable examples](https://github.com/spider-rs/spider/tree/main/examples)
- [API docs](https://docs.rs/spider) on docs.rs
- [Guides](https://spider.cloud/guides/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-guides) for recipes and integrations
- [Web scraper](https://spider.cloud/web-scraper/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-scraper) to try one page in the browser with no account
- [Discord](https://discord.spider.cloud) for questions, and [issues](https://github.com/spider-rs/spider/issues) for bugs

> "Very cool - and impressive speed!"
>
> A [Hacker News reader](https://news.ycombinator.com/item?id=42466282) on the launch thread

## Contributing

Pull requests are welcome. [`CONTRIBUTING.md`](https://github.com/spider-rs/spider/blob/main/CONTRIBUTING.md) covers setup and tests.

## License

[MIT](https://github.com/spider-rs/spider/blob/main/LICENSE)
