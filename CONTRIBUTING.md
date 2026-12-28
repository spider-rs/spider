# Contributing to Spider

Thanks for contributing to Spider, an open source web crawler and scraper in Rust. We welcome bug fixes, new features, documentation and performance work.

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
crates/
  spider/              Core crawling library (Website, Page, Configuration)
  spider_cli/          Command-line interface
  spider_mcp/          MCP server
  spider_worker/       Distributed crawling worker
  spider_utils/        CSS/XPath scraping utilities
  spider_agent/        AI-powered web automation agent (LLM integration, skills)
  spider_agent_html/   HTML extraction for agent pipelines
  spider_agent_types/  Shared types for the agent crate
packages/
  python/              Python package, spider_rs
  node/                Node.js package, @spider-rs/spider-rs
docs/                  Guides
examples/              73 runnable examples covering most features
benches/               Criterion benchmarks
```

Every crate takes its version from `[workspace.package]` in the root `Cargo.toml`. For a new version, change it there, in `[workspace.dependencies]` below it, and in `packages/`. `cargo xtask crates` publishes the crates and stops when a version differs. It also stops after `spider`, because `spider_cli` needs the new version in `Cargo.lock`. Run `cargo update -p spider@OLD --precise NEW`, commit, and run it again. `cargo xtask` lists the commands that build and publish the Python and Node.js packages.

## How to Contribute

### Reporting Bugs

Open an issue at [github.com/spider-rs/spider/issues](https://github.com/spider-rs/spider/issues) with:

- Steps to reproduce
- Expected vs. actual behavior
- Spider version, Rust version, and OS
- A minimal code example or URL that triggers the bug

### Suggesting Features

Open an issue describing:

- The use case and why it matters
- A proposed API or behavior
- A practical example showing how it would be used

### Pull Requests

1. Fork the repo and create a branch from `main`
2. Make your changes
3. Add or update tests for your changes
4. Run `cargo test` and ensure everything passes
5. Run `cargo fmt` to format your code
6. Open a pull request against `main`

#### PR Guidelines

- **One PR per feature or fix.** Do not mix in unrelated changes
- **Add tests** for new features and bug fixes. If that is difficult, say so in the PR and we'll help
- **Update docs.** If your change affects public API or behavior, update the relevant README or doc comments
- **Write clear commit messages.** Describe what changed and why
- **Keep PRs small.** Smaller PRs are easier to review and merge faster

### Feature Flags

Spider uses feature flags extensively. When adding new functionality:

- Gate optional dependencies behind a feature flag
- Add the flag to `crates/spider/Cargo.toml` with a descriptive comment
- Document the flag in the crate's README if it's user-facing
- Make sure the default feature set still compiles: `cargo check --no-default-features`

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

# Test the Python and Node.js packages
(cd packages/python && cargo test)
(cd packages/node && npm install && npm run build:debug && cargo test)

# Run benchmarks
cargo bench
```

## Code Style

- Follow standard Rust conventions (`cargo fmt`, `cargo clippy`)
- Use descriptive variable and function names
- Keep functions focused — prefer small functions over large ones
- Add doc comments (`///`) to public APIs

## Questions?

- Open a [GitHub Discussion](https://github.com/spider-rs/spider/discussions) for questions or ideas
- Join [Discord](https://discord.spider.cloud) for real-time help

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
