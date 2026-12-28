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

In Rust, `with_spider_cloud("key")` is the short form for `proxy` mode.

## Return formats

`raw` is the page's HTML and the default. `markdown`, `commonmark` and `text` work in every mode except `proxy`. The package reads the links first and converts the page after, so a markdown crawl still follows them. JSON, images and other files are left as they are.

In Rust, `with_return_formats` keeps several formats of each page, and `page.get_content_for("markdown")` returns one of them.

Some paths do not use the API. In the Rust crate these are `crawl_raw_send`, the calls that ask for Chrome by name, and pages that only the `sitemap` feature finds. The calls that ask for Chrome by name can load pages from your own machine. A page served from the local cache comes back as HTML. The Rust crate's `decentralized` feature ignores the Spider Cloud settings.

## Errors

If Spider Cloud refuses the key, or the account has no credits left, the crawl stops.

- Python raises `RuntimeError`.
- Node.js rejects the promise.
- Rust returns the reason from `website.get_spider_cloud_error()`.

In `proxy` mode a refused key does not raise. Each page fails instead, so check `status_code`.

A background crawl or a cron job cannot raise. A cron job tries again at its next run. Read `spider_cloud_error` in Python or `spiderCloudError` in Node.js.

## Which package to use

Use these packages when you want one crawler that runs locally or in the cloud. If you only call the Spider Cloud API, [`spider-client`](https://github.com/spider-rs/spider-clients) is smaller, has no native code and covers more of the API, such as search.
