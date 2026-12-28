# Get started with Python

```sh
pip install spider_rs
```

Wheels cover Python 3.9 and later on macOS, Windows x64, and Linux with glibc on x64 and arm64.

```python
from spider_rs import Website

website = Website("https://example.com").with_budget({"*": 50})
website.crawl(lambda page: print(page.status_code, page.url))
print(website.get_links())
```

The function runs for each page. An exception in it is printed, and the crawl goes on. Call `scrape()` instead of `crawl()` to keep the pages and read them with `get_pages()`.

To send the same crawl through [Spider Cloud](../cloud.md), set `SPIDER_CLOUD_API_KEY` and add one line:

```python
website.with_spider_cloud(return_format="markdown")
```

Pages that need JavaScript render in your own Chrome when you pass `headless=True` to `crawl`.
