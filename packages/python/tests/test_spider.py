"""Offline tests. Run them with `python -m unittest discover tests`."""

import asyncio
import json
import os
import pathlib
import subprocess
import sys
import unittest
import urllib.request

from spider_rs import Website, crawl

SERVER = pathlib.Path(__file__).resolve().parents[2] / "test-server.py"
CLOUD = ("SPIDER_CLOUD_API_KEY", "SPIDER_API_KEY", "SPIDER_CLOUD_API_URL", "SPIDER_CLOUD_PROXY_URL")


class SpiderTest(unittest.TestCase):
    def setUp(self):
        for name in CLOUD:
            os.environ.pop(name, None)
        # A process of its own: a crawl holds the GIL until it ends.
        self.server = subprocess.Popen([sys.executable, str(SERVER)], stdout=subprocess.PIPE, text=True)
        self.url = f"http://127.0.0.1:{int(self.server.stdout.readline())}"

    def tearDown(self):
        self.server.terminate()
        self.server.wait()
        self.server.stdout.close()

    def seen(self, kind):
        with urllib.request.urlopen(f"{self.url}/_seen") as res:
            return [r for r in json.load(res) if r["kind"] == kind]

    def use_cloud(self, key="good-key"):
        os.environ["SPIDER_CLOUD_API_KEY"] = key
        os.environ["SPIDER_CLOUD_API_URL"] = self.url
        os.environ["SPIDER_CLOUD_PROXY_URL"] = self.url

    def test_crawl_finds_every_page(self):
        website = Website(self.url + "/")
        website.crawl()
        self.assertEqual(len(website.get_links()), 8)

    def test_shortcut(self):
        async def run():
            return await crawl(self.url)

        self.assertEqual(len(asyncio.run(run()).pages), 8)

    def test_callback_gets_every_page(self):
        # The last pages are still queued when the crawl ends, so try often.
        for _ in range(20):
            pages = []
            Website(self.url).crawl(pages.append)
            self.assertEqual(len(pages), 8)
        self.assertTrue(all(p.status_code == 200 for p in pages))

    def test_scrape_keeps_pages(self):
        website = Website(self.url).with_blacklist_url(["/blog"])
        website.scrape()
        self.assertEqual(len(website.get_pages()), 5)

    def test_a_key_in_the_environment_does_not_turn_the_cloud_on(self):
        self.use_cloud()
        Website(self.url).crawl()
        self.assertEqual(len(self.seen("site")), 8)
        self.assertEqual(self.seen("proxy") + self.seen("api"), [])

    def test_cloud_returns_markdown_and_unblocks(self):
        self.use_cloud()
        pages = []
        Website(self.url).with_spider_cloud(return_format="markdown").crawl(pages.append)
        self.assertEqual(self.seen("site"), [])
        self.assertEqual([r["path"] for r in self.seen("api")], ["/blocked"])
        self.assertEqual(len(pages), 8)
        for page in pages:
            self.assertIn("# Page /", page.content)
            self.assertNotIn("<h1>", page.content)

    def test_cloud_api_mode(self):
        self.use_cloud()
        Website(self.url).with_spider_cloud("good-key", mode="api").crawl()
        self.assertEqual(self.seen("site") + self.seen("proxy"), [])
        self.assertEqual(len(self.seen("api")), 8)

    def test_a_missing_key_or_bad_option_raises(self):
        with self.assertRaisesRegex(ValueError, "SPIDER_CLOUD_API_KEY"):
            Website(self.url).with_spider_cloud()
        with self.assertRaisesRegex(ValueError, "mode"):
            Website(self.url).with_spider_cloud("k", mode="fast")

    def test_a_refused_key_raises(self):
        self.use_cloud("bad-key")
        website = Website(self.url).with_spider_cloud(mode="api")
        with self.assertRaisesRegex(RuntimeError, "refused the API key: bad key"):
            website.crawl()
        self.assertIn("bad key", website.spider_cloud_error)
        self.assertEqual(self.seen("site"), [])


if __name__ == "__main__":
    unittest.main()
