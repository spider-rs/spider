# Spider Cloud from the packages

The Rust, Python and Node.js packages can all send a crawl through [Spider Cloud](https://spider.cloud/?utm_source=github&utm_medium=docs&utm_campaign=cloud). Your code, limits and callbacks stay the same. The package still finds the links and decides what to fetch, and Spider Cloud fetches the pages.

Nothing is sent to Spider Cloud until you turn it on in code. A key in the environment is not enough.

## Turn it on

| | Call |
|---|---|
| Python | `website.with_spider_cloud(return_format="markdown")` |
| Node.js | `website.withSpiderCloud({ returnFormat: 'markdown' })` |
| Rust | `website.with_spider_cloud_config(SpiderCloudConfig::from_env()?.with_return_format("markdown"))` |

The key comes from `SPIDER_CLOUD_API_KEY`, then `SPIDER_API_KEY`, unless you pass one. Without a key the call fails, so a crawl you meant for the cloud never runs from your machine.

## Modes

| Mode | How a page is fetched | What it bills |
|---|---|---|
| `smart`, the default | Through the proxy. A blocked page goes to the scrape API. | Proxy use, plus an API call for each blocked page |
| `api` | Every page through the crawl API | An API call for each page |
| `fallback` | Through the proxy. A blocked page goes to the crawl API. | Proxy use, plus an API call for each blocked page |
| `proxy` | Through the proxy only | Proxy use |

A page counts as blocked on status 403, 429 or 5xx. `smart` also checks for an empty page and for the text of common challenge pages. [Pricing](https://spider.cloud/pricing/?utm_source=github&utm_medium=docs&utm_campaign=cloud) has the rates.

Set a page limit while you try things out. It caps the pages of a cloud crawl as it does a local one.

`proxy` mode cannot run a browser. Python and Node.js refuse to start one in that mode. In Rust, a browser started in `proxy` mode loads pages from your own machine.

In Rust, `SpiderCloudConfig::from_env()` starts in `smart` mode. `SpiderCloudConfig::new("key")` and `with_spider_cloud("key")` start in `proxy` mode.

## Return formats

`raw` is the page's HTML and the default. `markdown`, `commonmark` and `text` work in every mode except `proxy`. The package reads the links first and converts the page after, so a markdown crawl still follows them. JSON, images and other files are left as they are.

In Rust, `with_return_formats` keeps several formats of each page, and `page.get_content_for("markdown")` returns one of them.

Some paths do not use the API. In the Rust crate these are `crawl_raw_send`, the calls that ask for Chrome by name, and pages that only the `sitemap` feature finds. The calls that ask for Chrome by name can load pages from your own machine. A page served from the local cache comes back as HTML. The Rust crate's `decentralized` feature ignores the Spider Cloud settings.

## Remote browser

The Rust crate can also load every page in a browser on Spider Cloud. Add the `chrome` feature and pass a `SpiderBrowserConfig`. There is no Chrome to install or keep running.

```rust
use spider::configuration::SpiderBrowserConfig;
use spider::website::Website;

let browser = SpiderBrowserConfig::new(api_key).with_country("us");

let mut website = Website::new("https://example.com")
    .with_limit(10)
    .with_spider_browser_config(browser)
    .build()
    .unwrap();
```

`with_country` picks the country the pages open from. Screenshots and the other Chrome calls work as they do with a local Chrome. The connection URL holds your API key, so do not log `connection_url()`.

## Search

With the `search_spider_cloud` feature, `SpiderCloudProvider` returns ranked links for a query on the same key. [`spider_cloud_search.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_cloud_search.rs) searches, then reads the top results as markdown.

## Runnable examples

| You want | Example |
|---|---|
| A whole site saved as markdown files | [`spider_cloud_end_to_end.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_cloud_end_to_end.rs) |
| Markdown and HTML of every page from the API | [`spider_cloud_api.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_cloud_api.rs) |
| Your own requests through Spider's proxies | [`spider_cloud_proxy.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_cloud_proxy.rs) |
| A crawl in a remote browser | [`spider_browser_cloud.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_browser_cloud.rs) |
| Screenshots from a remote browser | [`spider_browser_cloud_screenshot.rs`](https://github.com/spider-rs/spider/blob/main/examples/spider_browser_cloud_screenshot.rs) |

## Errors

If Spider Cloud refuses the key, or the account has no credits left, the crawl stops.

- Python raises `RuntimeError`.
- Node.js rejects the promise.
- Rust returns the reason from `website.get_spider_cloud_error()`.

In `proxy` mode a refused key does not raise. Each page fails instead, so check `status_code`.

A background crawl or a cron job cannot raise. A cron job tries again at its next run. Read `spider_cloud_error` in Python or `spiderCloudError` in Node.js.

## Which package to use

Use these packages when you want one crawler that runs locally or in the cloud. If you only call the Spider Cloud API, [`spider-client`](https://github.com/spider-rs/spider-clients) is smaller, has no native code and covers more of the API, such as search.
