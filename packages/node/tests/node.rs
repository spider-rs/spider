//! Offline tests of the npm package. Each one runs a short script in Node.js.
//! Build the package first, with `npm run build:debug`.

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use test_server::{PAGES, Server};

#[path = "../../test_server.rs"]
mod test_server;

const SETUP: &str = r#"
const assert = require('node:assert/strict')
const { crawl, Website, Page, pageTitle } = require('./index.js')
const url = process.env.TEST_SITE
const PAGES = 8
"#;

/// Run a script against a new server. `key` is the Spider Cloud key in its environment.
fn node(key: Option<&str>, script: &str) -> Server {
  // One at a time: together, the servers can run out of open files.
  static TURN: Mutex<()> = Mutex::new(());
  let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
  let server = Server::start();
  let mut cmd = Command::new("node");
  cmd
    .current_dir(env!("CARGO_MANIFEST_DIR"))
    .args(["-e", &format!("{SETUP}\n;(async () => {{ {script} }})()")])
    .env("TEST_SITE", &server.url)
    .env_remove("SPIDER_CLOUD_API_KEY")
    .env_remove("SPIDER_API_KEY");
  if let Some(key) = key {
    cmd
      .env("SPIDER_CLOUD_API_KEY", key)
      .env("SPIDER_CLOUD_API_URL", &server.url)
      .env("SPIDER_CLOUD_PROXY_URL", &server.url);
  }
  let out = cmd.output().expect("node is installed");
  assert!(
    out.status.success(),
    "{}",
    String::from_utf8_lossy(&out.stderr)
  );
  server
}

#[test]
fn the_types_compile() {
  let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
  let out = Command::new(npx)
    .current_dir(env!("CARGO_MANIFEST_DIR"))
    .args([
      "--no-install",
      "tsc",
      "--noEmit",
      "--strict",
      "--types",
      "node",
      "index.d.ts",
    ])
    .output()
    .expect("npx is installed");
  assert!(
    out.status.success(),
    "{}",
    String::from_utf8_lossy(&out.stdout)
  );
  assert!(
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("index.d.ts")
      .exists()
  );
}

#[test]
fn the_crawl_shortcut_returns_links_and_pages() {
  node(
    None,
    "const { links, pages } = await crawl(url)
     assert.equal(links.length, PAGES)
     assert.equal(pages.length, PAGES)",
  );
}

#[test]
fn a_crawl_finds_every_page() {
  node(
    None,
    "const website = new Website(`${url}/`).withHeaders({ authorization: 'token' }).build()
     await website.crawl()
     assert.equal(website.getLinks().length, PAGES)",
  );
}

#[test]
fn a_scrape_keeps_its_pages() {
  node(
    None,
    "const website = new Website(url)
     await website.scrape()
     assert.equal(website.getPages().length, PAGES)",
  );
}

#[test]
fn a_budget_of_one_crawls_one_page() {
  node(
    None,
    "const website = new Website(`${url}/`).withBudget({ '*': 1 }).build()
     await website.crawl()
     assert.equal(website.getLinks().length, 1)",
  );
}

#[test]
fn blacklisted_paths_are_skipped() {
  node(
    None,
    "const website = new Website(url).withBlacklistUrl(['/blog', new RegExp('/books').source]).build()
     await website.crawl()
     const links = website.getLinks()
     assert.ok(links.length > 1)
     assert.ok(!links.some((l) => l.includes('/blog') || l.includes('/books')))",
  );
}

#[test]
fn a_page_event_carries_the_page() {
  node(
    None,
    "const titles = []
     await new Website(url).crawl((_err, page) => void titles.push(pageTitle(page)))
     assert.equal(titles.length, PAGES)
     assert.ok(titles.every((title) => title.startsWith('Page /')))",
  );
}

#[test]
fn a_smart_crawl_with_a_callback_ends() {
  node(
    None,
    "let pages = 0
     await new Website(url).crawlSmart(() => void pages++)
     assert.equal(pages, PAGES)",
  );
}

#[test]
fn a_subscription_receives_pages() {
  node(
    None,
    "const website = new Website(url)
     const pages = []
     const id = website.subscribe((_err, page) => void pages.push(page))
     await website.crawl()
     website.unsubscribe(id)
     assert.ok(pages.length > 1)",
  );
}

#[test]
fn a_single_page() {
  node(
    None,
    "const page = new Page(url)
     await page.fetch()
     assert.equal((await page.getLinks()).length, 5)
     assert.ok(page.getHtml().includes('<h1>Page /</h1>'))
     assert.ok(page.getBytes().length >= 100)",
  );
}

#[test]
fn fetch_resolves_with_its_own_page() {
  node(
    None,
    "for (let round = 0; round < 25; round++) {
       const pages = Array.from({ length: 8 }, () => new Page(url))
       const fetched = await Promise.all(pages.map((page) => page.fetch()))
       assert.ok(fetched.every((page, i) => page === pages[i]))
     }",
  );
}

#[test]
fn every_callback_has_run_when_the_crawl_resolves() {
  // The callback is slower than the crawl, so calls queue up.
  node(
    None,
    "const urls = new Set()
     await new Website(`${url}/many`).crawl((_err, page) => {
       const end = performance.now() + 1
       while (performance.now() < end);
       urls.add(page.url)
     })
     assert.equal(urls.size, 1501)
     assert.equal((await crawl(`${url}/many`)).pages.length, 1501)",
  );
}

#[test]
fn an_error_in_a_callback_rejects_the_crawl() {
  node(
    None,
    "let calls = 0
     const crawled = new Website(url).crawl(() => {
       calls += 1
       throw new Error('from the callback')
     })
     await assert.rejects(crawled, /from the callback/)
     assert.equal(calls, PAGES)",
  );
}

#[test]
fn proxy_mode_refuses_a_browser() {
  let server = node(
    None,
    "const website = new Website(url).withSpiderCloud({ apiKey: 'k', mode: 'proxy' })
     await assert.rejects(async () => website.crawl(undefined, false, true), /cannot run a browser/)
     await assert.rejects(async () => website.crawlSmart(), /cannot run a browser/)
     await assert.rejects(async () => website.runCron(), /cannot run a browser/)",
  );
  assert!(server.seen("site").is_empty());
}

#[test]
fn raw_content_and_export() {
  node(
    None,
    "const { readFile } = require('node:fs/promises')
     const website = new Website(url, true)
     let raw = 0
     await website.crawl((_err, page) => {
       raw += page.rawContent ? 1 : 0
       website.pushData(page)
     })
     await website.exportJsonlData('./storage/test.jsonl')
     assert.ok(raw > 1)
     assert.ok((await readFile('./storage/test.jsonl')).length > 0)",
  );
}

#[test]
fn a_key_in_the_environment_does_not_turn_the_cloud_on() {
  let server = node(Some("good-key"), "await new Website(url).crawl()");
  assert_eq!(server.seen("site").len(), PAGES);
  assert!(server.seen("proxy").is_empty() && server.seen("api").is_empty());
}

#[test]
fn the_cloud_returns_markdown_and_unblocks() {
  let server = node(
    Some("good-key"),
    "const website = new Website(url).withSpiderCloud({ returnFormat: 'markdown' })
     await website.scrape()
     const pages = website.getPages()
     assert.equal(pages.length, PAGES)
     assert.ok(pages.every((p) => p.content.includes('# Page /') && !p.content.includes('<h1>')))",
  );
  assert!(server.seen("site").is_empty());
  assert_eq!(server.seen("api"), ["/blocked"]);
}

#[test]
fn api_mode_sends_every_page_to_the_api() {
  let server = node(
    Some("good-key"),
    "await new Website(url).withSpiderCloud({ apiKey: 'good-key', mode: 'api' }).crawl()",
  );
  assert_eq!(server.seen("api").len(), PAGES);
  assert!(server.seen("site").is_empty() && server.seen("proxy").is_empty());
}

#[test]
fn a_missing_key_throws() {
  node(
    None,
    "assert.throws(() => new Website(url).withSpiderCloud(), /SPIDER_CLOUD_API_KEY/)",
  );
}

#[test]
fn a_refused_key_rejects() {
  let server = node(
    Some("bad-key"),
    "const website = new Website(url).withSpiderCloud({ mode: 'api' })
     await assert.rejects(async () => website.crawl(), /refused the API key: bad key/)
     assert.match(website.spiderCloudError ?? '', /bad key/)",
  );
  assert!(server.seen("site").is_empty());
}
