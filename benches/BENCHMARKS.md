# Benchmarks

This repository commits no result table. A crawl timed against a remote site measures the network between the two machines as much as the crawler, so a number is only useful beside the setup that produced it.

## Published runs

Dated runs of the hosted API, which runs this engine, are on the [Spider benchmarks page](https://spider.cloud/benchmarks/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=benches). Each one states its date and its method.

## Measure it yourself

[README.md](./README.md) has the commands. For a result you can trust:

- Serve the target site on the same machine as the bench.
- Use a machine that is doing nothing else. Shared CI runners vary from run to run.
- Record the commit, the machine and the date beside the number.

`SPIDER_BENCH_URL` sets the target for the crawl bench, and `SPIDER_BENCH_URL_LARGE` sets it for the large crawl.
