# Spider for Python

Crawl and scrape the web from Python, on your own machine or on [Spider Cloud](https://spider.cloud/?utm_source=pypi&utm_medium=directory&utm_campaign=spider-py). The crawler is the [spider](https://github.com/spider-rs/spider) Rust crate.

```sh
pip install spider_rs --find-links https://github.com/spider-rs/spider/releases/expanded_assets/v2.55.2
```

The packages are on [GitHub Releases](https://github.com/spider-rs/spider/releases). PyPI still has an older version, so keep `--find-links` in the command. In `requirements.txt`, put `--find-links` and the link on a line of their own.

```python
from spider_rs import Website

website = Website("https://example.com").with_budget({"*": 50})
website.crawl(lambda page: print(page.status_code, page.url))
```

## Use Spider Cloud

Set `SPIDER_CLOUD_API_KEY` and add one call. Requests then go out through Spider's proxies, and Spider runs the browsers for pages that need them.

```python
website.with_spider_cloud(return_format="markdown")
```

- [Get started with Python](https://github.com/spider-rs/spider/blob/main/docs/quickstart/python.md)
- [Modes, billing and errors](https://github.com/spider-rs/spider/blob/main/docs/cloud.md)

## Build from source

```sh
pip install maturin
maturin develop
cargo test
```

## License

MIT
