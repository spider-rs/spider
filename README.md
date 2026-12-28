<p align="center">
  <img src="https://raw.githubusercontent.com/spider-rs/spider/main/assets/spider-mark.svg" width="64" height="64" alt="Spider">
</p>

<h1 align="center">Spider</h1>

<p align="center">Crawl and scrape the web from Rust, Python or Node.js, on Spider Cloud or your own machine.</p>

<p align="center">
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/v/spider.svg" alt="Crates.io version"></a>
  <a href="https://crates.io/crates/spider"><img src="https://img.shields.io/crates/d/spider.svg?label=downloads" alt="Crates.io downloads"></a>
  <a href="https://pypi.org/project/spider_rs/"><img src="https://img.shields.io/pypi/v/spider_rs.svg" alt="PyPI version"></a>
  <a href="https://www.npmjs.com/package/@spider-rs/spider-rs"><img src="https://img.shields.io/npm/v/@spider-rs/spider-rs.svg" alt="npm version"></a>
  <a href="https://docs.rs/spider"><img src="https://docs.rs/spider/badge.svg" alt="Documentation"></a>
  <a href="https://github.com/spider-rs/spider/actions/workflows/rust.yml"><img src="https://github.com/spider-rs/spider/actions/workflows/rust.yml/badge.svg" alt="Build status"></a>
</p>

<p align="center">
  <a href="https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=nav">Spider Cloud</a> ·
  <a href="https://github.com/spider-rs/spider/tree/main/docs">Docs</a> ·
  <a href="https://github.com/spider-rs/spider/tree/main/examples">Examples</a> ·
  <a href="https://discord.spider.cloud">Discord</a>
</p>

Give Spider a URL and it crawls the site, handing you each page as it lands. It comes in two forms with the same API:

- [**Spider Cloud**](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=intro) is the hosted one. Requests go out through Spider's proxies, with exits in 199+ countries, and Spider runs the browsers for pages that need them.
- **Open source Spider** is the MIT licensed crawler you install. It runs on your machine, free and without an API key.

You move a crawl between them with one call.

## Install

```sh
cargo add spider                # Rust
npm install @spider-rs/spider-rs  # Node.js

# Python
pip install spider_rs --find-links https://github.com/spider-rs/spider/releases/expanded_assets/v2.55.1
```

The Python packages are on GitHub Releases. PyPI still has an older version, so keep `--find-links` in the command.

## Crawl with Spider Cloud

[**Get an API key**](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=cta), no card required, and set it as `SPIDER_CLOUD_API_KEY`. These examples print a site as markdown.

Python:

```python
from spider_rs import Website

website = Website("https://example.com").with_budget({"*": 10})
website.with_spider_cloud(return_format="markdown")
website.crawl(lambda page: print(page.url, page.content))
```

Node.js:

```js
import { Website } from '@spider-rs/spider-rs'

const website = new Website('https://example.com')
  .withBudget({ '*': 10 })
  .withSpiderCloud({ returnFormat: 'markdown' })

await website.crawl((_err, page) => console.log(page.url, page.content))
```

Rust:

```rust
use spider::configuration::SpiderCloudConfig;
use spider::{tokio, website::Website};

#[tokio::main]
async fn main() {
    let cloud = SpiderCloudConfig::from_env()
        .expect("set SPIDER_CLOUD_API_KEY")
        .with_return_format("markdown");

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

Each request goes through Spider's proxies. When a site blocks one, Spider sends that page to the scrape API, which can render it in a browser. [Spider Cloud from the packages](https://github.com/spider-rs/spider/blob/main/docs/cloud.md) lists the modes and what each one bills.

## Run it locally

Leave out the Spider Cloud call and the same code crawls from your machine. The crawler fetches over plain HTTP, and it can render pages that need JavaScript in headless Chrome. On an Apple M1 Max it crawled 100,000 pages over loopback in 3.9 seconds. The [benchmark](https://github.com/spider-rs/spider/blob/main/benches/BENCHMARKS.md) has the setup.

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

Spider finds the links, fetches them concurrently and stops when the site runs out or a limit you set is reached. Having `SPIDER_CLOUD_API_KEY` in your environment does not turn the cloud on.

## What runs where

| | Open source, on your machine | Spider Cloud |
|---|---|---|
| Crawl, follow links, stream pages | Yes | Yes |
| Pages that need JavaScript | Your own Chrome | Browsers run on Spider's side |
| Proxies | Bring your own | In every request, exits in 199+ countries |
| Scale | One machine, or your own `spider_worker` hosts | Managed, nothing to run |
| Price | Free, MIT licensed | Pay as you go, with cost set by the site and its tier. Unlimited from $40 a month. |

The [open source and cloud comparison](https://spider.cloud/open-source-vs-cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=table) has the measured difference, and [pricing](https://spider.cloud/pricing/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=table-pricing) has the rates.

## Other ways to run it

| You want | Run |
|---|---|
| Command-line tool | `cargo install spider_cli` |
| MCP server | `cargo install spider_mcp` |
| Only the Spider Cloud API, with no local crawler | `pip install spider-client` or `npm install @spider-cloud/spider-client` |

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

- Get started with [Rust](https://github.com/spider-rs/spider/blob/main/docs/quickstart/rust.md), [Python](https://github.com/spider-rs/spider/blob/main/docs/quickstart/python.md) or [Node.js](https://github.com/spider-rs/spider/blob/main/docs/quickstart/javascript.md)
- [73 runnable examples](https://github.com/spider-rs/spider/tree/main/examples)
- [API docs](https://docs.rs/spider) on docs.rs
- [Guides](https://spider.cloud/guides/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-guides) for recipes and integrations
- [Web scraper](https://spider.cloud/web-scraper/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=learn-scraper) to try one page in the browser with no account
- [Discord](https://discord.spider.cloud) for questions, and [issues](https://github.com/spider-rs/spider/issues) for bugs

## Contributing

Bug reports, fixes and new features are welcome. [`CONTRIBUTING.md`](https://github.com/spider-rs/spider/blob/main/CONTRIBUTING.md) covers setup and tests.

## License

[MIT](https://github.com/spider-rs/spider/blob/main/LICENSE)
