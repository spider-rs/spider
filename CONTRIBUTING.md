# Contributing to Spider

Spider 2.54 is the final feature version of this crate. Bug reports and small fixes are welcome, and security fixes ship as 2.54.x releases. We do not take pull requests that add features. The MIT license lets you add them in a fork.

## Getting Started

### Prerequisites

- [**Rust**](https://rustup.rs/) (edition 2021, stable toolchain)
- **Git**
- For Chrome/CDP features: a local Chrome or Chromium installation

### Setup

```bash
git clone https://github.com/spider-rs/spider.git
cd spider
cargo build
```

Run the test suite:

```bash
cargo test
```

For Chrome-specific tests:

```bash
cargo test --features chrome
```

### Project Structure

```
spider/              Core crawling library (Website, Page, Configuration)
spider_agent/        AI-powered web automation agent (LLM integration, skills)
spider_cli/          Command-line interface
spider_worker/       Distributed crawling worker
spider_utils/        CSS/XPath scraping utilities
spider_agent_html/   HTML extraction for agent pipelines
spider_agent_types/  Shared types for the agent crate
examples/            73 runnable examples covering most features
benches/             Criterion benchmarks
```

## How to Contribute

### Reporting Bugs

Open an issue at [github.com/spider-rs/spider/issues](https://github.com/spider-rs/spider/issues) with:

- Steps to reproduce
- Expected vs. actual behavior
- Spider version, Rust version, and OS
- A minimal code example or URL that triggers the bug

### Pull Requests

1. Fork the repo and create a branch from `main`
2. Make your changes
3. Add or update tests for your changes
4. Run `cargo test` and ensure everything passes
5. Run `cargo fmt` to format your code
6. Open a pull request against `main`

#### PR Guidelines

- **One PR per fix.** Do not mix in unrelated changes
- **Add a test** that fails without the fix. If that is difficult, say so in the PR and we'll help
- **Update docs** — if your change affects public API or behavior, update the relevant README or doc comments
- **Write clear commit messages** — describe what changed and why
- **Keep PRs small** — smaller PRs are easier to review and merge faster

### Testing

```bash
# Run all tests
cargo test

# Run tests for a specific crate
cargo test -p spider
cargo test -p spider_cli

# Run tests with a specific feature
cargo test --features chrome
cargo test --features cache

# Run benchmarks
cargo bench
```

## Code Style

- Follow standard Rust conventions (`cargo fmt`, `cargo clippy`)
- Use descriptive variable and function names
- Keep functions focused — prefer small functions over large ones
- Add doc comments (`///`) to public APIs

## Questions?

- Open a [GitHub Discussion](https://github.com/spider-rs/spider/discussions) for questions
- Join [Discord](https://discord.spider.cloud) for real-time help

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
