# Spider CLI

![crate version](https://img.shields.io/crates/v/spider_cli.svg)

A fast command-line spider (web crawler) for scraping websites.

## Dependencies

On Linux

- OpenSSL

Note: install `pkg-config` too, or cargo will not find `openssl`.

```bash
# On Ubuntu:
apt install pkg-config
```

## Usage

The CLI is a binary so do not add it to your `Cargo.toml` file.

```sh
# default install (includes chrome support)
cargo install spider_cli
# optional smart mode (HTTP first, browser fallback)
cargo install -F smart spider_cli
```

## Crawl without running proxies or browsers

[Spider Cloud](https://spider.cloud/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=spider-cli) runs the proxies and browsers for you. Sign in once, and the CLI stores your key and uses it for later crawls.

```sh
spider authenticate
spider --url https://choosealicense.com --spider-cloud-mode smart crawl -o
```

You can also pass a key with `--spider-cloud-key` or the `SPIDER_CLOUD_API_KEY` environment variable.

## Crawl from your machine

Without a key, the CLI crawls from your own machine. Pick the runtime mode per crawl.

```sh
# HTTP mode (default)
spider --url https://choosealicense.com crawl --output-links
```

```sh
# Browser mode on demand
spider --url https://choosealicense.com --headless crawl --output-links
```

```sh
# Force HTTP-only even in chrome-enabled builds
spider --url https://choosealicense.com --http crawl --output-links
```

Crawl and output all links visited to a file.

```sh
spider --url https://choosealicense.com crawl -o > spider_choosealicense.json
```

Download all HTML to a local destination. Pass the target folder with `-t`.

```sh
spider --url https://choosealicense.com download -t _temp_spider_downloads
```

Set a crawl budget and only crawl one domain.

```sh
spider --url https://choosealicense.com --budget "*,1" crawl -o
```

Set a crawl budget and only allow 10 pages matching the /blog/ path and limit all pages to 100.

```sh
spider --url https://choosealicense.com --budget "*,100,/blog/,10" crawl -o
```

Get all the resources for the page.

```sh
spider --url https://choosealicense.com --full-resources crawl -o
```

Scrape a page and return the content as Markdown, the usual input format for LLM and RAG pipelines.

```sh
spider --url https://choosealicense.com --return-format markdown scrape --output-html
```

Other supported formats: `raw` (default), `commonmark`, `text`, `xml`.

```sh
spider --url https://choosealicense.com --return-format text scrape --output-html
```

```sh
The fastest web crawler CLI written in Rust.

Usage: spider [OPTIONS] --url <URL> [COMMAND]

Commands:
  crawl     Crawl the website extracting links
  scrape    Scrape the website extracting html and links returning the output as jsonl
  download  Download html markup to destination
  help      Print this message or the help of the given subcommand(s)

Options:
  -u, --url <URL>
          The website URL to crawl
  -r, --respect-robots-txt
          Respect robots.txt file
  -s, --subdomains
          Allow sub-domain crawling
  -t, --tld
          Allow all tlds for domain
  -H, --return-headers
          Return the headers of the page.  Requires the `headers` flag enabled
  -v, --verbose
          Print page visited on standard output
  -D, --delay <DELAY>
          Polite crawling delay in milli seconds
      --limit <LIMIT>
          The max pages allowed to crawl
      --blacklist-url <BLACKLIST_URL>
          Comma seperated string list of pages to not crawl or regex with feature enabled
  -a, --agent <AGENT>
          User-Agent
  -B, --budget <BUDGET>
          Crawl Budget preventing extra paths from being crawled. Use commas to split the path followed by the limit ex: "*,1" - to only allow one page
  -E, --external-domains <EXTERNAL_DOMAINS>
          Set external domains to group with crawl
  -b, --block-images
          Block Images from rendering when using Chrome. Requires the `chrome_intercept` flag enabled
  -d, --depth <DEPTH>
          The crawl depth limits
      --accept-invalid-certs
          Dangerously accept invalid certficates
      --full-resources
          Gather all content that relates to the domain like css,jss, and etc
      --headless
          Use browser rendering mode (headless) for crawl/scrape/download. Requires the `chrome` feature
      --http
          Force HTTP-only mode (no browser rendering), even when built with `chrome`
  -p, --proxy-url <PROXY_URL>
          The proxy url to use
      --spider-cloud-key <SPIDER_CLOUD_KEY>
          Spider Cloud API key. Sign up at https://spider.cloud for an API key
      --spider-cloud-mode <SPIDER_CLOUD_MODE>
          Spider Cloud mode: proxy (default), api, fallback, or smart [default: proxy]
      --wait-for-idle-network <WAIT_FOR_IDLE_NETWORK>
          Wait for network request to be idle within a time frame period (500ms no network connections) with an optional timeout in milliseconds
      --wait-for-idle-network0 <WAIT_FOR_IDLE_NETWORK0>
          Wait for network request with a max timeout (0 connections) with an optional timeout in milliseconds
      --wait-for-almost-idle-network0 <WAIT_FOR_ALMOST_IDLE_NETWORK0>
          Wait for network to be almost idle with a max timeout (max 2 connections) with an optional timeout in milliseconds
      --wait-for-idle-dom <WAIT_FOR_IDLE_DOM>
          Wait for idle dom mutations for target element (defaults to "body") with a 30s timeout
      --wait-for-selector <WAIT_FOR_SELECTOR>
          Wait for a specific CSS selector to appear with a 60s timeout
      --wait-for-delay <WAIT_FOR_DELAY>
          Wait for a fixed delay in milliseconds
      --chrome-connection-url <CHROME_CONNECTION_URL>
          Connect to an existing Chrome DevTools Protocol endpoint
      --cookie <COOKIE>
          Cookie string to inject (e.g. "key=value; key2=value2")
      --stealth
          Enable stealth mode to avoid bot detection
  -W, --warc <WARC>
          Write crawled pages to a WARC 1.1 archive file at the given path
      --return-format <RETURN_FORMAT>
          Transform output format: raw (default), markdown, commonmark, text, xml [default: raw]
  -h, --help
          Print help
  -V, --version
          Print version
```

All features are available except the Website struct `on_link_find_callback` configuration option.
