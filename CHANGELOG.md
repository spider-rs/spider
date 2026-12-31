# CHANGELOG

## v2.55.3

1. docs: the README, the crate docs and the quickstarts open with crawling on Spider Cloud, with no proxies or browsers to run. Local crawling follows.
2. docs: new examples for the proxies alone, the API, a whole site saved as markdown, screenshots from a remote browser, and search.
3. This release has no code changes. The Python and Node.js packages are the same as 2.55.2, so 2.55.2 stays the published version of both.

## v2.55.2

1. fix(python): `website.stop()` works from the function you pass to `crawl`, `crawl_smart` or `scrape`. Before this it raised `RuntimeError: Already borrowed` and the crawl went on.

## v2.55.1

1. feat(website): `Website::subscribe_unbounded()` gives a reader every page of a crawl, however slowly it reads. `subscribe` still keeps a fixed number of pages and drops the oldest when a reader falls behind.
2. fix(scrape): `scrape`, `scrape_raw`, `scrape_smart` and `scrape_sitemap` read pages that way, so a busy machine cannot make them lose pages.

## v2.55.0

1. fix(spider_cloud): the `Api`, `Smart` and `Fallback` modes now call the Spider Cloud API. Before this, `Smart` and `Fallback` only used the proxy, and `Api` fetched pages from your own machine. **These modes now use API credits, as their docs describe.** `Api` is the default mode of `spider_cli` when a key is set. `Proxy` mode and crawls with no Spider Cloud settings are unchanged.
2. fix(spider_cloud): `with_return_format` and `with_return_formats` take effect in those three modes. Links are read from the HTML first, so a markdown crawl still follows them.
3. feat(spider_cloud): `Website::get_spider_cloud_error()` says why a crawl was refused. A bad key or an account with no credits stops the crawl.
4. fix(spider_cloud): with the `chrome` feature, `crawl`, `crawl_smart` and `scrape` no longer start a local Chrome in those three modes. `crawl_raw_send` and the calls that ask for Chrome by name do not use the API, and those Chrome calls can load pages from your own machine. The `decentralized` feature still ignores the Spider Cloud settings.
5. feat(spider_cloud): `SpiderCloudConfig::from_env()` reads the key from `SPIDER_CLOUD_API_KEY`, then `SPIDER_API_KEY`, and returns an error when neither is set. `from_options` takes the mode and return format as text.
6. feat: `spider_cloud` is a default feature. It adds the Spider Cloud code and does nothing until you turn it on in code. A key in the environment is not enough.
7. fix(cache): a new project that uses `cache`, `cache_mem` or another cache feature compiles again. `http-cache` and `http-cache-reqwest` stay on 1.0.0-alpha.7, because later versions move a part that Spider needs behind a feature.
8. fix(scrape): `scrape`, `scrape_raw`, `scrape_smart` and `scrape_sitemap` keep the pages still queued when the crawl ends. Before this, they could be lost.
9. fix(spider_cloud): a crawl never leaves from your own machine because of a bad key or an earlier local crawl. A key or proxy address that cannot be used now fails the crawl, and a `Website` that turns the cloud on after a local crawl gets a new client.

## v2.54.12

1. docs: the READMEs and crate docs start with Spider Cloud, then show local crawling. New features are welcome again. This release has no code changes.

## v2.54.11

1. docs only. This release has no code changes.

## v2.54.10

1. fix(security): the redirect guard checks targets against the IANA special-purpose address registries, in one classifier shared by the redirect policy and the connect-time check (#495).
2. fix(redirect): a redirect that stays on the same host is followed (#496).
3. fix(sitemap): stop reading the response body after a read error (#494).

## v2.54.9

1. feat(agent): Context.dev search provider behind `search_context`, with `AgentBuilder::with_search_context`. The `spider` crate forwards it as `agent_search_context` (#488).
2. feat(search): Spider Cloud search provider behind `search_spider_cloud`, with `AgentBuilder::with_search_spider_cloud`. The `spider` crate forwards it as `agent_search_spider_cloud` and adds it to the core search providers as `search_spider_cloud` (#489).
3. chore(deps): serde_json 1.0.157, which fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0650 (#490).

## v2.54.8

1. feat(website): `with_refuse_internal_hosts(true)` refuses any DNS name that resolves only to internal addresses. Off by default. `spider_worker` turns it on with `SPIDER_WORKER_BLOCK_PRIVATE_HOSTS`, and its address check now covers IPv6 private ranges (#484).

## v2.54.7

1. fix(security): a redirect host is checked against the addresses it resolves to, and subdomain and tld scope compares hosts by public suffix. `with_allow_internal_redirects(true)` restores the old redirect behavior. Reported by Ugur Celik (ucsurf) (#481).

## v2.54.6

1. fix(redirect): a redirect from a parallel backend or a custom `HttpFetchEngine` is admitted like a link. The CDP and WebDriver backends dropped the final URL, so a redirect target was sent up to three times. Each page is now sent once. An engine can call `fetch_engine::stop_at_redirect` and `carried_redirect_hops` to return the 3xx unfollowed, so spider admits the hop before the target is fetched (#478).

## v2.54.5

1. fix(crawl): a redirect the redirect policy refuses is not retried. A 301 to a blocked address or past `with_redirect_limit` returned 599, which counts as retryable, so the origin URL was fetched again on every retry and never sent. It now returns 310, the status a redirect loop already uses, and the origin is fetched once. A 503 is still retried (#475).

## v2.54.4

1. fix(crawl): a crawl sends each page once. Two `Website`s sharing one sqlite handler through `setup_shared_db` could both admit a link. A redirect target was never marked visited, so a link to it fetched and sent it again. The sitemap passes ignored the visited set on disk. `setup()` emptied a shared table. Links routed to disk with no database were dropped. `on_link_find` rewrote URLs after admission (#469, #470).
1. fix(crawl): a crawl fetches each URL from the origin once. A same-host redirect hop is admitted like a link before it is followed, so a target already visited is not downloaded again. The sitemap pass no longer probes `/` when the root was already read. The start URL is claimed once on a shared database. Pages behind a redirect still arrive under `with_limit` and `with_depth`, a stopped redirect is never retried or stored in the HTTP cache, and a redirect to the same URL is followed as before (#471).
1. perf(disk): a crawl batch is checked against sqlite in one pass (#468).
1. chore(deps): `cookie` 0.18.2 to 0.18.3 (RUSTSEC-2026-0594).

## v2.54.3

1. fix(website): a crawl no longer ends while links of the current batch still wait for a permit. With `with_concurrency_limit(Some(1))`, or with a shared semaphore that other crawls held, the crawl stopped after the first page that added no new link and dropped the rest of the batch (#460, #461). The fix covers every crawl loop: HTTP, HTTP send, cmd, Chrome, Chrome send, smart and WebDriver.

## v2.54.2

1. chore(deps): lockfile bumps past open RustSec advisories. `hickory-net`, `hickory-proto` and `hickory-resolver` 0.26.1 to 0.26.3, `quinn-udp` 0.5.15 to 0.5.16, `rustix` 1.1.4 to 1.1.6, `tokio` 1.53.1 to 1.53.3 (#453).

## v2.54.1

1. perf(website): the crawl entry points box their crawl body. `run_with_crawl_timeout` stored a by-value body twice, so `Website::crawl` was a 58,520 byte future around a 29,104 byte body with `chrome,smart,sitemap`. It is now 2,968 bytes, and `website/future_layout.rs` holds a 16 KiB budget on each entry point.
1. feat(page): classify a page as content, challenge, block or error (#434).
1. feat(chrome): browser pages can share the crawl's cookie jar, opt-in (#437).
1. feat(search): add the Keenable search provider, which needs no API key (#427).
1. fix(chrome): keep cookie scope and attributes when syncing with the jar (#435), and cap the jar-to-browser cookie sync before navigation (#447).
1. fix(chrome): report the document reached after the wait (#430).
1. fix(chrome): local DNS overrules the browser only while DnsGuard is on (#431).
1. fix(chrome): `PointerAssist` can turn off all synthetic pointer activity (#433).
1. fix(website): single-page crawls can opt in to robots.txt (#432).
1. fix(page): resolve a relative `<base href>` against the document URL (#428), and follow Atom entry links (#429).
1. fix: keep external links on a crawl's first page when streaming extraction declines (#438).
1. fix: `with_limit(0)` no longer panics in debug builds (#439).
1. fix(cli): ignore incomplete `--budget` pairs instead of panicking (#415).
1. perf: keep one WARC writer per `Website` instead of one per crawl (#418).

## v2.54.0

1. breaking(spider): remove `SpiderCloudMode::Unblocker`. The Spider Cloud unblocker endpoints are deprecated. Use `/scrape` (or `/ai/scrape`) with `stealth: true`. `Smart` mode now falls back to `POST /scrape` with `stealth: true`, and `SpiderCloudConfig::fallback_route` returns `"scrape"` for it.
1. breaking(agent): remove the `spider_cloud_unblocker` tool, `SpiderCloudToolConfig::include_unblocker` and `with_unblocker`. Use `spider_cloud_scrape` with `stealth: true` for bot-protected pages. The cloud examples do the same, and `SPIDER_CLOUD_FORCE_UNBLOCKER` is now `SPIDER_CLOUD_FORCE_STEALTH`.
1. breaking(cli): `--spider-cloud-mode unblocker` is gone.

## v2.53.5

1. fix(agent_types): `ToolCallingMode::Auto` matched no current Claude model — it tested for `claude-3`/`claude-4`, which never match the hyphenated point-release IDs (`claude-opus-4-8`, `claude-opus-5`, `claude-sonnet-5`, `claude-fable-5`, `claude-haiku-4-5`). Auto silently fell back to free-form JSON parsing on every current model. Now matched on version-proof family names, plus `gpt-5` and the o-series.
1. fix(agent_types): `supports_vision`/`supports_pdf` returned false for the current Claude families because the upstream `llm_models_spider` table lags new releases — screenshots were being silently filtered out. Added a local override layer that still delegates upstream for everything else.
1. perf(agent_types): cache the 41 action tool schemas in a `LazyLock` instead of rebuilding the `json!` trees per request; new zero-copy `all_static`/`common_static`/`all_values` accessors.
1. perf(agent): single-pass Aho-Corasick prompt classifier in the model router (1 alloc + ~19 substring scans -> 1 scan, per round).
1. perf(agent): `remove_tags` no longer lowercases and rebuilds the whole document per tag (~17 full-document allocations -> 1-3, per page).
1. perf(agent_html): parse the 19 cleaning selectors once into statics instead of re-parsing per page; byte-identical output.
1. perf(agent_types): drop per-round `format!` allocations and a retained full-page-HTML clone from the page-diff path.
1. chore: fix clippy warnings and formatting across the agent crates.

## v2.47.93

1. feat(cli): add `--return-format` flag for content transformation (markdown, commonmark, text, xml)
1. chore: fix clippy warnings and formatting across workspace
1. chore: remove cargo dependabot for Rust (too noisy), keep github-actions only
1. chore(deps): bump flexbuffers 2 -> 25, async-openai 0.32 -> 0.33
1. docs: rewrite README, add issue/PR templates, security policy, CI workflows
1. docs: add Contributor Covenant v2.1 Code of Conduct
1. docs: rewrite CONTRIBUTING.md and add zero-config quick start to README

## v2.45.22

1. fix(cache): proper HTTP staleness for Chrome-cached pages
1. fix(cache): Period policy bypasses HTTP `is_stale` for Chrome-rendered pages

## v2.45.21

1. fix(cache): enable `cache_chrome_hybrid_mem` feature for Chrome cache writes

## v2.45.19

1. fix(chrome): default `no_sandbox()` for headless BrowserConfig (#354)

## v2.45.18

1. feat(agent): per-round model pool routing for cost-optimized automation
1. test: comprehensive crawler-test.com integration suite (302 tests, 408 URLs)

## v2.45.17

1. perf(agent): skip model scoring for pools with 2 or fewer models

## v2.45.16

1. test(agent): comprehensive multi-LLM router reliability tests

## v2.45.15

1. feat(cli): add `--wait-for` capabilities to spider_cli (#352)

## v2.45.14

1. fix: Chrome mode honors `wait_for` config for networkIdle before HTML extraction

## v2.45.13

1. fix: smart mode lifecycle waiting -- match Chrome coverage without re-fetch

## v2.45.12

1. fix: auto-retry www. URLs on SSL protocol errors -- strip www prefix

## v2.45.11

1. fix: reject empty HTML from all cache and seeded resource paths

## v2.45.10

1. fix: invalidate empty HTML shell responses on cache read path

## v2.45.9

1. feat: deferred Chrome -- cache-only crawl phase before browser launch

## v2.45.8

1. feat: cache-first fast path -- skip browser/HTTP when cache has data

## v2.45.7

1. fix: add `Website::with_hedge()` forwarding method

## v2.45.5

1. feat: add work-stealing (hedged requests) for slow crawl requests
1. fix: skip HTML-specific heuristics in cache empty check for non-HTML content
1. fix: skip caching empty/near-empty HTML responses

## v2.45.3

1. fix(uring_fs): fix compile errors when io_uring feature is enabled

## v2.45.2

1. perf(io_uring): add StreamingWriter for streaming file I/O

## v2.45.1

1. feat(io_uring): expand io_uring integration for file I/O
1. refactor(agent): extract types and HTML cleaning into `spider_agent_types` and `spider_agent_html` crates

## v2.45.0

1. chore(deps): bump hashbrown 0.15 → 0.16
1. chore(deps): bump strum 0.26 → 0.27
1. chore(deps): bump thiserror 1 → 2
1. chore(deps): bump indexmap 1 → 2
1. chore(deps): bump async-openai 0.29 → 0.32
1. chore(deps): bump tiktoken-rs 0.7 → 0.9
1. chore(deps): bump sysinfo 0.35 → 0.38
1. chore(deps): bump quick-xml 0.38 → 0.39
1. chore(deps): bump criterion 0.5 → 0.8
1. fix(openai): update async-openai imports for v0.32 types::chat module
1. fix(page): use resolver().resolve_element() for quick-xml 0.39

## v2.44.42

1. feat(agent): integrate llm_models_spider v0.1.9 with smart model selection
1. perf(website): use `take()` instead of `clone()` for subdomain base URL

## v2.44.41

1. fix(website): use page's own URL for relative link resolution on subdomains (#351)

## v2.44.40

1. docs: add all missing feature flags (`spider_cloud`, `agent`, `search`, `webdriver`, `wreq`, `adblock`, `simd`, `tracing`, etc.)
1. docs: add Spider Cloud and Chrome rendering integration examples

## v2.44.39

1. refactor(agent): move all skill content to `spider_skills` crate (110 skills via `include_str!`)

## v2.44.38

1. feat(agent): add L15-L48 not-a-robot skills (34 new levels)
1. feat(agent): add NEST engine loop for recursive nested challenges
1. feat(agent): add CIRCLE engine loop for drawing challenges
1. feat(agent): add haiku benchmark for agent evaluation

## v2.44.37

1. fix: add `should_use_chrome_ai` and `use_chrome_ai` to stub `RemoteMultimodalConfigs` (chrome-only builds)

## v2.44.36

1. feat(agent): add L8-L14 not-a-robot skills (license plate, nested, whack-a-mole, waldo, chihuahuas, reverse, affirmations)
1. feat(agent): add WAM engine loop for whack-a-mole challenges
1. feat(agent): Chrome AI element probe improvements

## v2.44.33

1. feat(cache): optimize automation caching for skip-browser flows

## v2.44.30

1. feat: add spider cloud end-to-end examples

## v2.44.29

1. feat(agent): improve remote multimodal automation reliability

## v2.44.28

1. feat(agent): expose optional automation reasoning in metadata

## v2.44.26

1. feat(spider_cli): add runtime `--http` and `--headless` mode controls

## v2.44.25

1. feat(agent): dual-model routing with per-endpoint URL and API key configuration
1. feat(agent): extraction-only mode optimization for single-round data extraction

## v2.44.21

1. fix: feature flag compilation across `wreq`, `agent_full`, and `cache` combos
1. fix: `agent_full` memvid `!Send` compat via `spawn_blocking`
1. fix: `cache_chrome_hybrid` GEMINI_CLIENT lazy_static cfg gate
1. fix: `detect_cf_turnstyle` cfg gate (chrome, not real_browser)

## v2.44.20

1. fix: broken `chrome` feature — missing `relevant` field and cfg gate on `detect_cf_turnstyle` (#349)

## v2.44.18

1. feat(agent): add URL-level relevance pre-filter for crawling — classify URLs via text model before fetching, skip irrelevant ones
1. feat(agent): add `url_prefilter` and `relevance_gate` configuration

## v2.44.17

1. perf: trie `entry_ref` optimization (-11% lookup time)
1. perf: robot parser hoisted `to_lowercase` (-13% parse time)
1. perf: `prepare_url` byte indexing optimization

## v2.44.16

1. feat(agent): add relevance gate for remote multimodal — LLM returns `relevant: true|false`, irrelevant pages get wildcard budget refunded

## v2.44.15

1. perf: trie 49-70% faster via optimized hot paths
1. perf: robot parser 50% faster
1. perf: HTML cleaner selector merging
1. chore: add criterion benchmarks for trie, robot parser, and URL preparation

## v2.44.13

1. feat(spider): add `spider_cloud` integration and S3 skills loading

## v2.44.12

1. feat(spider_agent): add dual-model routing (vision + text model selection)
1. feat(spider_agent): add long-term experience memory for automation sessions

## v2.44.10

1. feat(spider_agent): improve skill triggers and board reading for web challenges

## v2.44.9

1. feat(spider_agent): add Claude-optimized automation features
1. feat(agent): add `pre_evaluate` field on skills — engine runs JS before LLM inference

## v2.44.8

1. feat(spider_agent): add concurrent page spawning with `OpenPage` action

## v2.44.7

1. feat(spider_agent): integrate `llm_models_spider` for auto-updated vision model detection

## v2.44.6

1. feat(spider): enable HTTP extraction without `agent_chrome` feature

## v2.44.5

1. feat(agent): enhance CAPTCHA handling and lock system prompt
1. feat(agent): Chrome AI (Gemini Nano) integration — on-device LLM via `LanguageModel` API

## v2.44.3

1. feat(agent): consolidate automation into `spider_agent` with seamless feature integration
1. feat: granular `AutomationUsage` tracking (tokens, api_calls, screenshots)
1. feat(spider_agent): add usage limits, custom tools, and granular tracking

## v2.43.22

1. feat(automation): add `api_calls` tracking to AutomationUsage
1. feat(page): make `remote_multimodal_usage` and `extra_remote_multimodal_data` work for HTTP-only crawls (not just Chrome)
1. feat(page): add `usage` field to AutomationResults for per-result token tracking

## spider_agent v0.5.1

1. feat(automation): add `api_calls` tracking to AutomationUsage for counting LLM API calls

## v2.43.21

1. chore(spider): update spider_agent dependency to 0.5

## spider_agent v0.5.0

1. feat(actions): add complete WebAutomation parity with 17 new ActionType variants
   - Click variants: ClickAll, ClickPoint, ClickHold, ClickHoldPoint, ClickDrag, ClickDragPoint, ClickAllClickable
   - Wait variants: WaitFor, WaitForWithTimeout, WaitForNavigation, WaitForDom, WaitForAndClick
   - Scroll variants: ScrollX, ScrollY, InfiniteScroll
   - Input: Fill (clear + type)
   - Chain control: ValidateChain
1. feat(automation): add PromptUrlGate for URL-based prompt/config overrides
   - Exact URL matching
   - Path-prefix matching (case-insensitive)
   - Per-URL config overrides
1. feat(browser): add comprehensive browser methods for all new action types
   - click_all, click_point, click_hold, click_hold_point
   - click_drag, click_drag_point, click_all_clickable
   - wait_for_timeout, wait_for_navigation, wait_for_dom, wait_and_click
   - scroll_x, scroll_y, infinite_scroll
   - fill, find_elements, get_element_bounds
1. feat(config): add system_prompt, system_prompt_extra, user_message_extra to AutomationConfig

## v2.43.20

1. fix(spider): fix doctest and update chromey for adblock compatibility
1. fix(search): use reqwest::Client directly for cache feature compatibility
1. chore(spider): update spider_agent dependency to 0.4

## spider_agent v0.4.0

1. feat(cache): add SmartCache with size-aware LRU eviction and TTL expiration
1. feat(executor): add ChainExecutor for parallel step execution with response caching
1. feat(executor): add BatchExecutor for efficient batch processing
1. feat(executor): add PrefetchManager for predictive page loading
1. feat(router): add ModelRouter for smart model selection based on task complexity
1. feat(llm): add MessageContent helper methods (as_text, full_text, is_text, has_images)
1. fix(config): default ModelPolicy now allows High tier routing

## spider_agent v0.3.0

1. feat(automation): add comprehensive automation module with action chains
1. feat(automation): add self-healing selector cache with LRU eviction
1. feat(automation): add content analysis for smart screenshot decisions
1. feat(automation): add configurable model policies and retry strategies

## spider_agent v0.2.0

1. feat(memory): enhance memory with URL, action, and extraction history
1. feat(webdriver): add webdriver support via thirtyfour
1. feat(browser): add chrome browser and temp storage support

## v2

### Multimodal AI Integration

1. feat(openai): OpenAI integration for dynamic browser scripting and automation
1. feat(gemini): Gemini AI support for intelligent web interaction
1. feat(solver): built-in Gemini Nano support for web challenge solving
1. feat(chrome): remote multimodal web automation with vision capabilities
1. feat(automation): token usage tracking for LLM-powered extraction

### Agentic Web Automation

1. feat(automation): simplified agentic APIs - `act()`, `observe()`, `extract()`
1. feat(automation): agentic memory for multi-round automation sessions
1. feat(automation): prompt-based website configuration
1. feat(automation): selector cache with self-healing and LRU eviction
1. feat(automation): structured outputs with ExtractionSchema
1. feat(automation): autonomous agent with action chaining and error recovery
1. feat(automation): intelligent screenshot detection based on content analysis
1. feat(automation): byte-size-based smart HTML cleaning for optimal performance
1. feat(llm_json): robust JSON parsing from LLM outputs with thinking model support

### WebDriver Support

1. feat(webdriver): WebDriver support via thirtyfour crate
1. feat(webdriver): Selenium Grid and remote browser connectivity
1. feat(webdriver): multi-browser support (Chrome, Firefox, Edge)
1. feat(webdriver): stealth mode with spider_fingerprint integration
1. feat(webdriver): automation script support
1. feat(webdriver): screenshot capabilities

### Web Search Integration

1. feat(search): web search integration with multiple providers
1. feat(search): Serper.dev, Brave Search, Bing, and Tavily AI Search support
1. feat(search): `search_and_extract()` for combined search + data extraction
1. feat(search): `research()` method for multi-source topic research

### spider_agent Crate

1. feat(agent): standalone concurrent-safe multimodal agent crate
1. feat(agent): feature-gated LLM providers (OpenAI, OpenAI-compatible)
1. feat(agent): feature-gated search providers (Serper, Brave, Bing, Tavily)
1. feat(agent): Chrome browser automation support
1. feat(agent): smart caching with LRU eviction and TTL expiration
1. feat(agent): high-performance chain executor with parallel step support
1. feat(agent): batch processing and prefetch management
1. feat(agent): smart model routing based on task complexity

### Browser & Chrome Enhancements

1. feat(chrome): remote cache support (disk and memory)
1. feat(chrome): skip browser mode with smart HTML cleaning
1. feat(chrome): adblock integration via chromey
1. feat(chrome): idle network detection for page load completion
1. feat(chrome): auto geo-detection
1. feat(chrome): max page bytes control
1. feat(smart): improved smart mode with JS rendering detection
1. feat(smart): Imperva and sessionStorage detection handling

### Anti-Bot & Security

1. feat(antibot): anti-bot detection capabilities
1. feat(fingerprint): centralized browser fingerprint emulation
1. feat(fingerprint): header emulation for stealth
1. feat(solver): deterministic and AI-powered web challenge solvers
1. feat(solver): Lemin solver support
1. feat(firewall): firewall integration for request filtering

### Data Processing

1. feat(transform): HTML transformation crate with spider_transformations
1. feat(css_scraping): CSS/XPath scraping with spider_utils
1. feat(page): metadata extraction from pages
1. feat(website): seeded page link and metadata extraction
1. feat(decentralized): improved decentralized crawling with remote multimodal support

### Performance & Infrastructure

1. feat(cache): hybrid caching (Chrome + HTTP cache)
1. feat(cache): memory and disk cache options
1. feat(cmd): command-line crawling support
1. feat(disk): shared state multi-profiling
1. perf(website): reduced unnecessary clones and allocations
1. chore(chrome): stabilized concurrent screenshot handling

## v1.98.0

1. feat(whitelist): whitelist routes to only crawl.

## v1.85.0

1. feat(openai): use OpenAI to dynamically drive the browser.

## v1.84.1

1. feat(chrome): add chrome_headless_new flag

## v1.83.11

1. chore(chrome): add wait_for events

## v1.60.0

1. feat(smart): add smart mode feature flag (HTTP until JS Rendering is needed per page)

## v1.50.1

1. feat(cron): add cron feature flag [#153]

## v1.36.0

1. feat(sync): subscribe to page updates to perform async handling of data

## v1.31.0

1. feat(js): add init of script parsing

## v1.30.5

1. feat(worker): add tls support

## v1.30.3

1. chore(request): add custom domain redirect policy

## v1.30.2

1. chore(glob): fix glob crawl establish

## v1.30.1

1. chore(crawl): fix crawl asset detection and trailing start

## v1.29.0

1. feat(fs): add temp storage resource handling (#112)
1. feat(url-glob): URL globbing (#113) thanks to [@roniemartinez](https://github.com/roniemartinez))

## v1.28.5

1. chore(request): fix resource success handling

## v1.28.0

1. feat(proxies): add proxy support

## v1.27.2

1. feat(decentralization): add workload split

## v1.19.36

1. perf(crawl): add join handle task management

## v1.19.26

1. perf(links): add fast pre serialized url anchor link extracting and reduced memory usage
1. perf(links): fix case sensitivity handling
1. perf(crawl): reduce memory usage on link gathering
1. chore(crawl): remove `Website.reset` method and improve crawl handling resource usage ( `reset` not needed now )
1. chore(crawl): add heap usage of links visited
1. perf(crawl): massive scans capability to utilize more cpu
1. feat(timeout): add optional `configuration.request_timeout` duration
1. build(tokio): remove unused `net` feature
1. chore(docs): add missing scrape section

## v1.10.7

- perf(req): enable brotli
- chore(tls): add ALPN tls defaults
- chore(statics): add initial static media ignore
- chore(robots): add shared client handling across parsers
- feat(crawl): add subdomain and tld crawling

## v1.6.1

- perf(links): filter dup links after async batch
- chore(delay): fix crawl delay thread groups
- perf(page): slim channel page sending required props

## v1.5.3

- feat(regex): add optional regex black listing

## v1.5.0

- chore(bin): fix bin executable [#17](https://github.com/madeindjs/spider/pull/17/commits/b41e25fc507c6cd3ef251d2e25c97b936865e1a9)
- feat(cli): add cli separation binary [#17](https://github.com/madeindjs/spider/pull/17/commits/b41e25fc507c6cd3ef251d2e25c97b936865e1a9)
- feat(robots): add robots crawl delay respect and ua assign [#24](https://github.com/madeindjs/spider/pull/24)
- feat(async): add async page body gathering
- perf(latency): add connection re-use across request [#25](https://github.com/madeindjs/spider/pull/25)

## v1.4.0

- feat(cli): add cli ability ([#16](https://github.com/madeindjs/spider/pull/16) thanks to [@j-mendez](https://github.com/j-mendez))
- feat(concurrency): dynamic concurrent cpu defaults ([#15](https://github.com/madeindjs/spider/pull/15) thanks to [@j-mendez](https://github.com/j-mendez))
- docs: add a changelog

## v1.3.1

- fix(crawl): fix field type ([#14](https://github.com/madeindjs/spider/pull/14) thanks to [@j-mendez](https://github.com/j-mendez))

## v1.3.0

- feat(crawl): callback to run when link is found ([#13](https://github.com/madeindjs/spider/pull/13) thanks to [@j-mendez](https://github.com/j-mendez))

## v1.2.0

- Add User Agent configuration ([#5](https://github.com/madeindjs/spider/pull/5) thanks to [@Dragnucs](https://github.com/Dragnucs))
- Add polite delay ([#6](https://github.com/madeindjs/spider/pull/6) thanks to [@Dragnucs](https://github.com/Dragnucs) )

## v1.1.3

- Handle page get errors ([#4](https://github.com/madeindjs/spider/pull/4) thanks to [@Dragnucs](https://github.com/Dragnucs))
- Fix link resolution ([#3](https://github.com/madeindjs/spider/pull/3) thanks to [@Dragnucs](https://github.com/Dragnucs))
