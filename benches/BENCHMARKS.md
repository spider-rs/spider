# Benchmarks

## Local crawl throughput

[`examples/local_throughput.rs`](../examples/local_throughput.rs) serves a generated site from memory on loopback and times a full crawl of it with the default configuration. Nothing leaves the machine, so the result measures the crawler and the loopback socket.

```sh
cargo run --release --example local_throughput
```

| Date | Machine | Site | Time | Pages a second |
|---|---|---|---|---|
| 2026-12-01 | Apple M1 Max, 10 cores, macOS | 10,000 pages of about 4 KB | 0.28 s | 35,700 |
| 2026-12-01 | Apple M1 Max, 10 cores, macOS | 100,000 pages of about 4 KB | 3.94 s | 25,400 |

Each row is the median of three runs: 0.280 s, 0.280 s and 0.315 s for the small site, and 3.30 s, 3.94 s and 4.36 s for the large one. The machine was busy with other work during both, so a quiet machine should do better. `PAGES` sets the size of the site and defaults to 100,000. The server runs in the same process as the crawler, so both share the cores, and the last figure the example prints is the number of requests the server answered, which equals the page count when no page is fetched twice.

## Other benches

[README.md](./README.md) covers the Criterion benches. For a result you can trust:

- Serve the target site on the same machine as the bench.
- Use a machine that is doing nothing else. Shared CI runners vary from run to run.
- Record the commit, the machine and the date beside the number.

## Spider Cloud

Dated runs of the hosted API, which runs this engine, are on the [Spider benchmarks page](https://spider.cloud/benchmarks/?utm_source=github&utm_medium=readme&utm_campaign=github-readme-top-of-funnel&utm_content=benches). Each one states its date and its method.
