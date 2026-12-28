# Spider for Node.js

Crawl and scrape the web from Node.js, on your own machine or on [Spider Cloud](https://spider.cloud/?utm_source=npm&utm_medium=directory&utm_campaign=spider-nodejs). The crawler is the [spider](https://github.com/spider-rs/spider) Rust crate.

```sh
npm install @spider-rs/spider-rs
```

```js
import { Website } from '@spider-rs/spider-rs'

const website = new Website('https://example.com').withBudget({ '*': 50 })
await website.crawl((_err, page) => console.log(page.statusCode, page.url))
```

## Use Spider Cloud

Set `SPIDER_CLOUD_API_KEY` and add one call. Requests then go out through Spider's proxies, and Spider runs the browsers for pages that need them.

```js
website.withSpiderCloud({ returnFormat: 'markdown' })
```

- [Get started with Node.js](https://github.com/spider-rs/spider/blob/main/docs/quickstart/javascript.md)
- [Modes, billing and errors](https://github.com/spider-rs/spider/blob/main/docs/cloud.md)

## Build from source

```sh
npm install
npm run build:debug
npm test
```

The build writes `index.js` and `index.d.ts`. The tests are in Rust and run scripts in Node.js.

## License

MIT
