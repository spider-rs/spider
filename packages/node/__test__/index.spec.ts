// Offline tests: test-server.py is both the site and Spider Cloud.
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { readFile } from 'node:fs/promises'
import { join } from 'node:path'
import test from 'ava'
import { crawl, Website, Page, type NPage, pageTitle } from '../index.js'

const PAGES = 8
const python = process.platform === 'win32' ? 'python' : 'python3'

type Seen = { kind: string; path: string; route?: string }

/** Start a server for one test. */
async function serve(t: { teardown(fn: () => void): void }) {
  const server = spawn(python, [join(__dirname, '../../test-server.py')], { stdio: ['ignore', 'pipe', 'inherit'] })
  t.teardown(() => void server.kill())
  const [port] = await once(server.stdout, 'data')
  const url = `http://127.0.0.1:${parseInt(String(port))}`
  const seen = async (kind: string): Promise<Seen[]> => {
    const all = (await (await fetch(`${url}/_seen`)).json()) as Seen[]
    return all.filter((r) => r.kind === kind)
  }
  return { url, seen }
}

function useCloud(url: string, key = 'good-key') {
  process.env.SPIDER_CLOUD_API_KEY = key
  process.env.SPIDER_CLOUD_API_URL = url
  process.env.SPIDER_CLOUD_PROXY_URL = url
}

// The cloud settings are read from the environment, so tests take turns.
test.beforeEach(() => {
  for (const name of ['SPIDER_CLOUD_API_KEY', 'SPIDER_API_KEY', 'SPIDER_CLOUD_API_URL', 'SPIDER_CLOUD_PROXY_URL']) {
    delete process.env[name]
  }
})

test.serial('the crawl shortcut returns links and pages', async (t) => {
  const { url } = await serve(t)
  const { links, pages } = await crawl(url)
  t.is(links.length, PAGES)
  t.is(pages.length, PAGES)
})

test.serial('a crawl finds every page', async (t) => {
  const { url } = await serve(t)
  const website = new Website(`${url}/`).withHeaders({ authorization: 'token' }).build()
  await website.crawl()
  t.is(website.getLinks().length, PAGES)
})

test.serial('a scrape keeps its pages', async (t) => {
  const { url } = await serve(t)
  const website = new Website(url)
  await website.scrape()
  t.is(website.getPages().length, PAGES)
})

test.serial('a budget of one crawls one page', async (t) => {
  const { url } = await serve(t)
  const website = new Website(`${url}/`).withBudget({ '*': 1 }).build()
  await website.crawl()
  t.is(website.getLinks().length, 1)
})

test.serial('blacklisted paths are skipped', async (t) => {
  const { url } = await serve(t)
  const website = new Website(url).withBlacklistUrl(['/blog', new RegExp('/books').source]).build()
  await website.crawl()
  t.false(website.getLinks().some((l) => l.includes('/blog') || l.includes('/books')))
})

test.serial('a page event carries the page', async (t) => {
  const { url } = await serve(t)
  const titles: string[] = []
  await new Website(url).crawl((_err: Error | null, page: NPage) => void titles.push(pageTitle(page)))
  t.is(titles.length, PAGES)
  t.true(titles.every((title) => title.startsWith('Page /')))
})

test.serial('a smart crawl with a callback ends', async (t) => {
  const { url } = await serve(t)
  let pages = 0
  await new Website(url).crawlSmart(() => void pages++)
  t.is(pages, PAGES)
})

test.serial('a subscription receives pages', async (t) => {
  const { url } = await serve(t)
  const website = new Website(url)
  const pages: NPage[] = []
  const id = website.subscribe((_err: Error | null, page: NPage) => void pages.push(page))
  await website.crawl()
  website.unsubscribe(id)
  t.true(pages.length > 1)
})

test.serial('a single page', async (t) => {
  const { url } = await serve(t)
  const page = new Page(url)
  await page.fetch()
  t.is((await page.getLinks()).length, 5)
  t.true(page.getHtml().includes('<h1>Page /</h1>'))
  t.true(page.getBytes().length >= 100)
})

test.serial('fetch resolves with its own page', async (t) => {
  const { url } = await serve(t)
  for (let round = 0; round < 25; round++) {
    const pages = Array.from({ length: 8 }, () => new Page(url))
    const fetched = await Promise.all(pages.map((page) => page.fetch()))
    t.true(fetched.every((page, i) => page === pages[i]))
  }
})

test.serial('every callback has run when the crawl resolves', async (t) => {
  const { url } = await serve(t)
  const urls = new Set<string>()
  await new Website(`${url}/many`).crawl((_err: Error | null, page: NPage) => {
    // Slower than the crawl, so calls queue up.
    const end = performance.now() + 1
    while (performance.now() < end);
    urls.add(page.url)
  })
  t.is(urls.size, 1501)
  t.is((await crawl(`${url}/many`)).pages.length, 1501)
})

test.serial('an error in a callback rejects the crawl', async (t) => {
  const { url } = await serve(t)
  let calls = 0
  const crawled = new Website(url).crawl(() => {
    calls += 1
    throw new Error('from the callback')
  })
  await t.throwsAsync(crawled, { message: /from the callback/ })
  t.is(calls, PAGES)
})

test.serial('proxy mode refuses a browser', async (t) => {
  const { url, seen } = await serve(t)
  const website = new Website(url).withSpiderCloud({ apiKey: 'k', mode: 'proxy' })
  await t.throwsAsync(() => website.crawl(undefined, false, true), { message: /cannot run a browser/ })
  await t.throwsAsync(() => website.crawlSmart(), { message: /cannot run a browser/ })
  await t.throwsAsync(() => website.runCron(), { message: /cannot run a browser/ })
  t.is((await seen('site')).length, 0)
})

test.serial('raw content and export', async (t) => {
  const { url } = await serve(t)
  const website = new Website(url, true)
  const outputFile = './storage/test.jsonl'
  let raw = 0
  await website.crawl((_err: Error | null, page: NPage) => {
    raw += page.rawContent ? 1 : 0
    website.pushData(page)
  })
  await website.exportJsonlData(outputFile)
  t.true(raw > 1)
  t.true((await readFile(outputFile)).length > 0)
})

test.serial('a key in the environment does not turn the cloud on', async (t) => {
  const { url, seen } = await serve(t)
  useCloud(url)
  await new Website(url).crawl()
  t.is((await seen('site')).length, PAGES)
  t.is((await seen('proxy')).length + (await seen('api')).length, 0)
})

test.serial('the cloud returns markdown and unblocks', async (t) => {
  const { url, seen } = await serve(t)
  useCloud(url)
  const website = new Website(url).withSpiderCloud({ returnFormat: 'markdown' })
  await website.scrape()
  const pages = website.getPages()
  t.is((await seen('site')).length, 0)
  t.deepEqual(
    (await seen('api')).map((r) => r.path),
    ['/blocked'],
  )
  t.is(pages.length, PAGES)
  t.true(pages.every((p) => p.content.includes('# Page /') && !p.content.includes('<h1>')))
})

test.serial('api mode sends every page to the api', async (t) => {
  const { url, seen } = await serve(t)
  useCloud(url)
  await new Website(url).withSpiderCloud({ apiKey: 'good-key', mode: 'api' }).crawl()
  t.is((await seen('api')).length, PAGES)
  t.is((await seen('site')).length + (await seen('proxy')).length, 0)
})

test.serial('a missing key throws', (t) => {
  t.throws(() => new Website('http://127.0.0.1').withSpiderCloud(), { message: /SPIDER_CLOUD_API_KEY/ })
})

test.serial('a refused key rejects', async (t) => {
  const { url, seen } = await serve(t)
  useCloud(url, 'bad-key')
  const website = new Website(url).withSpiderCloud({ mode: 'api' })
  await t.throwsAsync(() => website.crawl(), { message: /refused the API key: bad key/ })
  t.regex(website.spiderCloudError ?? '', /bad key/)
  t.is((await seen('site')).length, 0)
})
