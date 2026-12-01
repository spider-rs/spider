# Benches

[![Benches](https://github.com/spider-rs/spider/actions/workflows/bench.yml/badge.svg)](https://github.com/spider-rs/spider/actions/workflows/bench.yml)

Criterion benches for the `spider` crate.

| Bench | What it times |
|---|---|
| [`crawl.rs`](./crawl.rs) | A full crawl of one site with Spider, 10 samples. It can time three other crawlers against the same site, each switched on by an env var. |
| [`core.rs`](./core.rs) | Micro-benchmarks of parts inside the crate. |

## Run them

```sh
cargo bench --bench core
SPIDER_BENCH_URL=http://localhost:3000 cargo bench --bench crawl
```

`SPIDER_BENCH_URL` picks the site to crawl. Point it at a site you serve on the same machine, as [the CI workflow](../.github/workflows/bench.yml) does, so the result measures the crawler and not your network. Set `BENCH_GO_COLLY=true`, `BENCH_NODE_CRAWLER=true` or `BENCH_C_WGET=true` to add the other crawlers. They need Go, Node.js and `wget` installed.

[BENCHMARKS.md](./BENCHMARKS.md) says where published results live.
