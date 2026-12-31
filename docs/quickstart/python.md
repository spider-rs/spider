# Get started with Python

```sh
pip install spider_rs --find-links https://github.com/spider-rs/spider/releases/expanded_assets/v2.55.2
```

The packages are on [GitHub Releases](https://github.com/spider-rs/spider/releases). PyPI still has an older version, so keep `--find-links` in the command. In `requirements.txt`, put `--find-links` and the link on a line of their own.

Wheels cover Python 3.9 and later on macOS, Windows x64, and Linux with glibc on x64 and arm64.

Set `SPIDER_CLOUD_API_KEY` and this crawl runs on [Spider Cloud](../cloud.md). You run no proxies and no browser, and each page comes back as markdown:

```python
from spider_rs import Website

website = Website("https://example.com").with_budget({"*": 50})
website.with_spider_cloud(return_format="markdown")
website.crawl(lambda page: print(page.url, page.content))
```

Leave out `with_spider_cloud` and the same crawl runs from your machine and needs no key:

```python
from spider_rs import Website

website = Website("https://example.com").with_budget({"*": 50})
website.crawl(lambda page: print(page.status_code, page.url))
print(website.get_links())
```

The function runs for each page. An exception in it is printed, and the crawl goes on. Call `website.stop()` in it to end the crawl early. Call `scrape()` instead of `crawl()` to keep the pages and read them with `get_pages()`.

On your machine, pages that need JavaScript render in your own Chrome when you pass `headless=True` to `crawl`.

## More examples

Set a header and skip part of a site. Every `with_` method returns the website:

```python
website = (
    Website("https://example.com")
    .with_user_agent("my-crawler")
    .with_headers({"authorization": "token"})
    .with_blacklist_url(["/private"])
)
website.crawl()
```

Subscribe to pages while a crawl runs:

```python
website.subscribe(lambda page, _id: print(page.url, page.status_code))
website.crawl()
```

Save a screenshot of each page. This needs Chrome:

```python
website.with_screenshot({
    "params": {"cdp_params": None, "full_page": True, "omit_background": False},
    "bytes": False,
    "save": True,
    "output_dir": None,
})
website.crawl(headless=True)
```
