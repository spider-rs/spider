# Benches

[![Benches](https://github.com/spider-rs/spider/actions/workflows/bench.yml/badge.svg)](https://github.com/spider-rs/spider/actions/workflows/bench.yml)

Criterion benches for the `spider` crate.

| Bench | What it times |
|---|---|
| [`crawl.rs`](./crawl.rs) | A full crawl of one site, 10 samples. It runs Spider, then [Colly](./go_colly.rs), [node-crawler](./node_crawler.rs) and `wget` against the same site. |
| [`core.rs`](./core.rs) | Micro-benchmarks of parts inside the crate. |

## Run them

```sh
cargo bench --bench core
SPIDER_BENCH_URL=http://localhost:3000 cargo bench --bench crawl
```

`SPIDER_BENCH_URL` picks the site to crawl. Point it at a site you serve on the same machine, as [the CI workflow](../.github/workflows/bench.yml) does, so the result measures the crawler and not your network. The Colly, node-crawler and `wget` runs need Go, Node.js and `wget` installed.

[BENCHMARKS.md](./BENCHMARKS.md) says where published results live.
