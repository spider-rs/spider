# Get started with Node.js

```sh
npm install @spider-rs/spider-rs
```

npm also installs the native binary for macOS, Windows, and Linux with glibc on x64 and arm64. Node.js 18 or later is required.

```js
import { Website } from '@spider-rs/spider-rs'

const website = new Website('https://example.com').withBudget({ '*': 50 })
await website.crawl((_err, page) => console.log(page.statusCode, page.url))
console.log(website.getLinks())
```

The function runs for each page, and every call has returned when `crawl` resolves. An error in it rejects the promise once the crawl ends. Call `scrape()` instead of `crawl()` to keep the pages and read them with `getPages()`.

To send the same crawl through [Spider Cloud](../cloud.md), set `SPIDER_CLOUD_API_KEY` and add one call:

```js
website.withSpiderCloud({ returnFormat: 'markdown' })
```

Pages that need JavaScript render in your own Chrome when the third argument of `crawl` is `true`.
