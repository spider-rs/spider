# Examples

First `git clone https://github.com/spider-rs/spider.git` and `cd spider`. Use the release flag for the best performance `--release` when running the examples below.
For the chrome examples, run the [headless-browser](https://github.com/spider-rs/headless-browser) project as a headless Docker container, or launch your own local [chrome-headless-shell](https://developer.chrome.com/blog/chrome-headless-shell).

## Crawl without running proxies or browsers

These run on [Spider Cloud](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=examples). Set `SPIDER_CLOUD_API_KEY` first. There is no Chrome to start and no proxy list to keep.

A whole site saved as markdown files in `./storage/` [End to end](./spider_cloud_end_to_end.rs).

- `cargo run --example spider_cloud_end_to_end --features="spider/sync spider/spider_cloud"`

Each page printed as markdown [Markdown](./spider_cloud_markdown.rs).

- `cargo run --example spider_cloud_markdown --features="spider/sync spider/spider_cloud"`

Markdown and HTML of every page from the API [API](./spider_cloud_api.rs).

- `cargo run --example spider_cloud_api --features="spider/sync spider/spider_cloud"`

Your own requests through Spider's proxies [Proxy](./spider_cloud_proxy.rs).

- `cargo run --example spider_cloud_proxy --features="spider/sync spider/spider_cloud"`

A crawl in a remote browser [Remote browser](./spider_browser_cloud.rs).

- `cargo run --example spider_browser_cloud --features="spider/sync spider/chrome spider/spider_cloud"`

Screenshots from a remote browser, saved in `./storage/` [Remote browser screenshot](./spider_browser_cloud_screenshot.rs).

- `cargo run --example spider_browser_cloud_screenshot --features="spider/sync spider/chrome spider/spider_cloud"`

A web search, then the top results as markdown [Search](./spider_cloud_search.rs).

- `cargo run --example spider_cloud_search --features="spider/sync spider/spider_cloud spider/search_spider_cloud" -- "rust async runtime"`

The examples below run on your machine and need no key.

## Basic

Simple concurrent crawl [Simple](./example.rs).

- `cargo run --example example`

Subscribe to realtime changes [Subscribe](./subscribe.rs).

- `cargo run --example subscribe`

Subscribe to realtime changes [Subscribe](./subscribe_multiple.rs).

- `cargo run --example subscribe_multiple`

Live handle index mutation example [Callback](./callback.rs).

- `cargo run --example callback`

Enable log output [Debug](./debug.rs).

- `cargo run --example debug`

Scrape the webpage and gather html [Scrape](./scrape.rs).

- `cargo run --example scrape`

Scrape and download the html file to fs [Download HTML](./download.rs). \*Note: Enable feature flag [full_resources] to gather all files like css, jss, and etc.

- `cargo run --example download`

Scrape and download html to react components and store to fs [Download to React Component](./download.rs).

- `cargo run --example download_to_react`

Crawl the page and output the links via [Serde](./serde.rs).

- `cargo run --example serde --features serde`

Crawl links with a budget of amount of pages allowed [Budget](./budget.rs).

- `cargo run --example budget`

Crawl links at a given cron time [Cron](./cron.rs).

- `cargo run --example cron`

Crawl links with chrome headless rendering [Chrome](./chrome.rs).

- `cargo run --example chrome --features chrome`

Crawl links with chrome headed rendering [Chrome](./chrome.rs).

- `cargo run --example chrome --features chrome_headed`

Crawl links with chrome headless rendering remote connections [Chrome](./chrome.rs).

- `cargo run --example chrome_remote --features chrome`

Crawl links with view port configuration [Chrome Viewport](./chrome_viewport.rs).

- `cargo run --example chrome_viewport --features chrome`

Take a screenshot of a page during crawl [Chrome Screenshot](./chrome_screenshot.rs).

- `cargo run --example chrome_screenshot --features="spider/sync spider/chrome spider/chrome_store_page"`

Crawl links with smart mode detection. Runs HTTP by default until Chrome Rendering is needed. [Smart](./smart.rs).

- `cargo run --example smart --features smart`

Use different encodings for the page. [Encoding](./encoding.rs).

- `cargo run --example encoding --features encoding`

Use advanced configuration re-use. [Advanced Configuration](./advanced_configuration.rs).

- `cargo run --example advanced_configuration`

Use chrome hybrid caching. [Chrome Cache Hybrid](./cache_chrome_hybrid.rs).

- `cargo run --example cache_chrome_hybrid --features="spider/sync spider/chrome spider/cache_chrome_hybrid"`

End-to-end remote cache warm + skip-browser return path using `HYBRID_CACHE_ENDPOINT` (index_cache_server / hybrid_cache_server). [Remote Cache Skip Browser](./cache_remote_skip_browser.rs).

- `HYBRID_CACHE_ENDPOINT=http://127.0.0.1:8080 cargo run --example cache_remote_skip_browser --features="spider/sync spider/chrome spider/chrome_remote_cache" -- https://example.com/`

Use URL globbing for a domain. [URL Globbing](./url_glob.rs).

- `cargo run --example glob --features glob`

Use URL globbing for a domain and subdomains. [URL Globbing Subdomains](./url_glob_subdomains.rs).

- `cargo run --example url_glob_subdomains --features glob`

Downloading files in a subscription. [Subscribe Download](./subscribe_download.rs).

- `cargo run --example subscribe_download`

Add links to gather mid crawl. [Queue](./queue.rs).

- `cargo run --example queue`

Use OpenAI to get custom Javascript to run in a browser. [OpenAI](./openai.rs). Make sure to set OPENAI_API_KEY=$MY_KEY as an env variable or pass it in before the script.

- `cargo run --example openai`

or 

- `OPENAI_API_KEY=replace_me_with_key cargo run --example openai`

or setting multiple actions to drive the browser

- `OPENAI_API_KEY=replace_me_with_key cargo run --example openai_multi`

or to get custom data from the GPT with JS scripts if needed.

- `OPENAI_API_KEY=replace_me_with_key cargo run --example openai_extra`

## Remote Multimodal (OpenRouter / Vision+Text)

Single page extraction from a book details page [Remote Multimodal Scrape](./remote_multimodal_scrape.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_scrape --features "spider/sync spider/chrome spider/agent_chrome"`

Multi-page extraction by crawling from a category page [Remote Multimodal Multi](./remote_multimodal_multi.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_multi --features "spider/sync spider/chrome spider/agent_chrome"`

Dual-model routing (vision + text model split) [Remote Multimodal Dual](./remote_multimodal_dual.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_dual --features "spider/sync spider/chrome spider/agent_chrome"`

Dual-model multi-round automation [Remote Multimodal Dual Automation](./remote_multimodal_dual_automation.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_dual_automation --features "spider/sync spider/chrome spider/agent_chrome"`

Quote extraction with structured JSON output [Remote Multimodal Quotes](./remote_multimodal_quotes.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_quotes --features "spider/sync spider/chrome spider/agent_chrome"`

Listing page product extraction [Remote Multimodal Listing](./remote_multimodal_listing.rs).

- `OPEN_ROUTER=replace_me_with_key cargo run --example remote_multimodal_listing --features "spider/sync spider/chrome spider/agent_chrome"`
