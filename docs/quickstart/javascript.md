# Get started with Node.js

```sh
npm install @spider-rs/spider-rs
```

npm also installs the native binary for macOS, Windows, and Linux with glibc on x64 and arm64. Node.js 18 or later is required.

Set `SPIDER_CLOUD_API_KEY` and this crawl runs on [Spider Cloud](../cloud.md). You run no proxies and no browser, and each page comes back as markdown:

```js
import { Website } from '@spider-rs/spider-rs'

const website = new Website('https://example.com')
  .withBudget({ '*': 50 })
  .withSpiderCloud({ returnFormat: 'markdown' })

await website.crawl((_err, page) => console.log(page.url, page.content))
```

Leave out `withSpiderCloud` and the same crawl runs from your machine and needs no key:

```js
import { Website } from '@spider-rs/spider-rs'

const website = new Website('https://example.com').withBudget({ '*': 50 })
await website.crawl((_err, page) => console.log(page.statusCode, page.url))
console.log(website.getLinks())
```

The function runs for each page, and every call has returned when `crawl` resolves. An error in it rejects the promise once the crawl ends. Call `scrape()` instead of `crawl()` to keep the pages and read them with `getPages()`.

On your machine, pages that need JavaScript render in your own Chrome when the third argument of `crawl` is `true`.

## More examples

Subscribe to pages while a crawl runs:

```js
const id = website.subscribe((_err, page) => console.log(page.url, website.size))
await website.crawl()
website.unsubscribe(id)
```

Crawl on a schedule:

```js
const website = new Website('https://example.com').withCron('1/5 * * * * *').build()
const job = await website.runCron((_err, page) => console.log(page.url))
setTimeout(() => job.stop(), 40000)
```

Ask an OpenAI model to act on the page, then save a screenshot. This needs Chrome and `OPENAI_API_KEY`:

```js
const website = new Website('https://example.com')
  .withBudget({ '*': 1 })
  .withOpenai({ model: 'gpt-4o', prompt: 'Search for movies', max_tokens: 100 })
  .withScreenshot({
    params: { cdp_params: null, full_page: true, omit_background: false },
    bytes: false,
    save: true,
    output_dir: null,
  })
await website.crawl((_err, page) => console.log(page.content), false, true)
```
