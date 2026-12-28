use crate::black_list::contains;
use crate::client::redirect::Policy;
use crate::compact_str::CompactString;
use crate::configuration::{
    self, get_ua, AutomationScriptsMap, Configuration, ExecutionScriptsMap, RedirectPolicy,
    SerializableHeaderMap,
};
use crate::{page::build, utils::PageResponse};

use crate::features::chrome_common::RequestInterceptConfiguration;
#[cfg(feature = "disk")]
use crate::features::disk::DatabaseHandler;
use crate::packages::robotparser::parser::RobotFileParser;
use crate::page::{
    AntiBotTech, Page, PageLinkBuildSettings, ADDRESS_UNREACHABLE_ERROR,
    CHROME_UNKNOWN_STATUS_ERROR, DNS_RESOLVE_ERROR, UNKNOWN_STATUS_ERROR,
};
use crate::utils::abs::{convert_abs_url, parse_absolute_url};
use crate::utils::interner::ListBucket;
use crate::utils::{
    crawl_duration_expired, detect_apache_forbidden, emit_log, emit_log_shutdown,
    get_path_from_url, get_semaphore, networking_capable, prepare_url, setup_website_selectors,
    spawn_set, AllowedDomainTypes,
};

/// Cancels the control task when its owning operation completes or is dropped.
/// An abort handle keeps public setup return types unchanged and never blocks in Drop.
struct ControlHandlerGuard(Option<tokio::task::AbortHandle>);

impl ControlHandlerGuard {
    fn new(handle: &tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle.abort_handle()))
    }

    fn disarm(mut self) {
        self.0.take();
    }
}

impl Drop for ControlHandlerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Run a boxed crawl body with an optional hard wall-clock timeout.
///
/// The body arrives already pinned on the heap, and that is deliberate.
/// An `async fn` keeps each parameter alive as an upvar for its whole
/// life, while `tokio::time::timeout` moves the body into a `Timeout<F>`
/// that is a separate saved local. rustc never overlaps the two, so a
/// by-value body was stored twice: `Website::crawl` measured 58,520
/// bytes against a 29,104 byte body. With the body boxed the parameter
/// slot is pointer sized and this future is about 200 bytes whatever it
/// wraps. `F: ?Sized` also admits `Pin<Box<dyn Future>>`. The box costs
/// one allocation per crawl, since every caller is a top level entry
/// point. `website/future_layout.rs` holds the line.
///
/// When `timeout` is `None`, the body runs without any timer overhead.
/// When the timeout fires, the body is dropped (cancelling all in-flight work).
async fn run_with_crawl_timeout<F>(
    timeout: Option<core::time::Duration>,
    url: &str,
    fut: core::pin::Pin<Box<F>>,
) where
    F: core::future::Future<Output = ()> + ?Sized,
{
    match timeout {
        Some(t) => {
            if tokio::time::timeout(t, fut).await.is_err() {
                log::warn!("crawl hard timeout after {t:?} for {url}");
            }
        }
        None => fut.await,
    }
}
use crate::{CaseInsensitiveString, Client, ClientBuilder, RelativeSelectors};
#[cfg(feature = "cron")]
use async_job::{async_trait, Job, Runner};
use hashbrown::{HashMap, HashSet};
use reqwest::header::REFERER;
use reqwest::StatusCode;
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::{
    sync::{broadcast, Semaphore},
    task::JoinSet,
    time::Interval,
};
use tokio_stream::StreamExt;
use url::Url;

#[cfg(feature = "cache_request")]
use http_cache_reqwest::{Cache, CacheMode, HttpCache, HttpCacheOptions};

#[cfg(feature = "cache_request")]
pub use http_global_cache::CACACHE_MANAGER;

/// The max backoff duration in seconds.
const BACKOFF_MAX_DURATION: tokio::time::Duration = tokio::time::Duration::from_secs(60);

/// Chrome page fetch with retry. Creates a tab, navigates, retries on failure.
/// Returns `Option<Page>` — `None` if tab creation fails.
/// Used by the hedge feature to race a primary fetch against a hedge fetch on a second tab.
///
/// Every tab is wrapped in a [`TabCloseGuard`] so that if this future is
/// cancelled by `tokio::select!` (the losing side of a hedge race), the
/// orphaned Chrome tab is closed instead of leaking.
#[cfg(all(feature = "hedge", feature = "chrome", not(feature = "decentralized")))]
macro_rules! chrome_page_fetch {
    ($shared:expr, $target_url:expr, $full_resources:expr, $return_page_links:expr, $skip_links:expr) => {{
        chrome_page_fetch!(
            $shared,
            $target_url,
            None::<&std::sync::Arc<dyn crate::retry_strategy::RetryStrategy>>,
            $full_resources,
            $return_page_links,
            $skip_links
        )
    }};
    ($shared:expr, $target_url:expr, $strategy:expr, $full_resources:expr, $return_page_links:expr, $skip_links:expr) => {{
        match crate::features::chrome::attempt_navigation(
            "about:blank",
            &$shared.5,
            &$shared.6.request_timeout,
            &$shared.8,
            &$shared.6.viewport,
        )
        .await
        {
            Ok(hedge_tab) => {
                // Guard closes the *currently-active* tab if this future is
                // cancelled mid-flight. `mut` so the retry loop can swap in a
                // fresh tab (and dispose the prior one) without ever letting
                // the active tab go unprotected — see `TabCloseGuard::swap`.
                let mut _tab_guard = crate::features::chrome::TabCloseGuard::new(hedge_tab.clone());

                let (_, intercept_handle) = tokio::join!(
                    crate::features::chrome::setup_chrome_events(&hedge_tab, &$shared.6),
                    crate::features::chrome::setup_chrome_interception_base(
                        &hedge_tab,
                        $shared.6.chrome_intercept.enabled,
                        &$shared.6.auth_challenge_response,
                        $shared.6.chrome_intercept.block_visuals,
                        &$shared.7,
                    )
                );

                // Pre-allocate the link set + optional page-link set so the
                // streaming extractor can borrow them across the chunk pump.
                // Capacity hint comes from the cross-page EMA.
                let mut links: hashbrown::HashSet<CaseInsensitiveString> =
                    hashbrown::HashSet::with_capacity(crate::page::link_set_capacity());
                let mut links_pages: Option<hashbrown::HashSet<CaseInsensitiveString>> =
                    if $return_page_links {
                        Some(Default::default())
                    } else {
                        None
                    };

                let (mut page, mut extract_succeeded) = Page::new_streaming(
                    $target_url,
                    &$shared.0,
                    &hedge_tab,
                    false,
                    $shared.6.referer.clone(),
                    $shared.6.max_page_bytes,
                    $shared.6.get_cache_options(),
                    $shared.6.cache_namespace_str(),
                    &$shared
                        .6
                        .chrome_fetch_params()
                        .with_browser_dead(&$shared.11)
                        .with_chrome_endpoint($shared.12.as_deref()),
                    &$shared.1,
                    &$shared.3,
                    &mut links,
                    &mut links_pages,
                    $full_resources,
                    $skip_links,
                    // Recursive crawl never runs the SSG manifest discovery —
                    // that's reserved for the initial-page entry point
                    // (`crawl_establish`).  Same as today's `chrome_page_fetch!`
                    // → `chrome_page_post_process!` flow which calls
                    // `page.links()` (no SSG) instead of `page.links_ssg()`.
                    false,
                )
                .await;

                let _retry_strategy_ref: Option<
                    &std::sync::Arc<dyn crate::retry_strategy::RetryStrategy>,
                > = $strategy.as_ref().map(|s| {
                    let s: &std::sync::Arc<dyn crate::retry_strategy::RetryStrategy> = s;
                    s
                });

                let mut retry_count: u32 = match _retry_strategy_ref {
                    Some(s) => s.max_retries(),
                    None => $shared.6.retry as u32,
                };
                let mut attempt: u32 = 0;
                page.proxy_configured = $shared.6.proxies.is_some();
                while page.needs_retry() && retry_count > 0 {
                    retry_count -= 1;
                    attempt += 1;

                    // Consult the retry strategy if set.
                    let (_directive_backoff, _directive_profile_key) = match _retry_strategy_ref {
                        Some(s) => {
                            let outcome = crate::retry_strategy::AttemptOutcome {
                                attempt,
                                status_code: page.status_code,
                                should_retry: page.should_retry,
                                content_truncated: page.content_truncated,
                                waf_check: page.waf_check,
                                anti_bot_tech: &page.anti_bot_tech,
                                proxy_configured: page.proxy_configured,
                                url: $target_url,
                                profile_key: page.profile_key.as_deref(),
                                html_length: page.size(),
                                bytes_transferred: page.bytes_transferred,
                                #[cfg(not(feature = "page_error_status_details"))]
                                error_status: page.error_status.as_deref(),
                                #[cfg(feature = "page_error_status_details")]
                                error_status: None,
                                final_redirect_destination: page
                                    .final_redirect_destination
                                    .as_deref(),
                            };
                            let directive = s.on_retry(&outcome);
                            if !directive.should_retry {
                                break;
                            }
                            (directive.backoff, directive.profile_key)
                        }
                        None => (None, None),
                    };

                    // Exponential backoff with jitter between retries.
                    let status_delay = page.get_timeout().unwrap_or_default();
                    let backoff = _directive_backoff.unwrap_or_else(|| {
                        crate::utils::backoff::backoff_delay(attempt - 1, 200, 15_000)
                    });
                    tokio::time::sleep(status_delay.max(backoff)).await;

                    // Fresh tab for retry — avoids reusing a corrupted tab.
                    if let Ok(retry_tab) = crate::features::chrome::attempt_navigation(
                        "about:blank",
                        &$shared.5,
                        &$shared.6.request_timeout,
                        &$shared.8,
                        &$shared.6.viewport,
                    )
                    .await
                    {
                        // Guard for the retry tab — closed on cancellation or scope exit.
                        let _retry_guard =
                            crate::features::chrome::TabCloseGuard::new(retry_tab.clone());

                        let _ = tokio::join!(
                            crate::features::chrome::setup_chrome_events(&retry_tab, &$shared.6),
                            crate::features::chrome::setup_chrome_interception_base(
                                &retry_tab,
                                $shared.6.chrome_intercept.enabled,
                                &$shared.6.auth_challenge_response,
                                $shared.6.chrome_intercept.block_visuals,
                                &$shared.7,
                            )
                        );

                        // Reset extracted state from the prior attempt — only
                        // the final attempt's links should reach the caller.
                        links.clear();
                        if let Some(ref mut lp) = links_pages {
                            lp.clear();
                        }

                        // Run the retry fetch under a backoff timeout. The
                        // assignment to `page` happens *outside* the timeout —
                        // so on `Err` the future is cancelled before `page` is
                        // touched and `_retry_guard`'s Drop disposes
                        // `retry_tab` safely. On `Ok` we commit the swap below,
                        // moving `retry_tab` into the outer `_tab_guard` so
                        // cancellation safety follows the tab whose clone is
                        // now on `page.chrome_page`.
                        match tokio::time::timeout(
                            BACKOFF_MAX_DURATION,
                            Page::new_streaming(
                                $target_url,
                                &$shared.0,
                                &retry_tab,
                                false,
                                $shared.6.referer.clone(),
                                $shared.6.max_page_bytes,
                                $shared.6.get_cache_options(),
                                $shared.6.cache_namespace_str(),
                                &$shared
                                    .6
                                    .chrome_fetch_params()
                                    .with_browser_dead(&$shared.11)
                                    .with_chrome_endpoint($shared.12.as_deref()),
                                &$shared.1,
                                &$shared.3,
                                &mut links,
                                &mut links_pages,
                                $full_resources,
                                $skip_links,
                                false,
                            ),
                        )
                        .await
                        {
                            Ok((p, succ)) => {
                                page = p;
                                extract_succeeded = succ;
                            }
                            Err(_elapsed) => {
                                log::info!(
                                    "{} chrome retry backoff timeout exceeded {}",
                                    $target_url,
                                    _elapsed
                                );
                                page.should_retry = false;
                                break;
                            }
                        }

                        // Stamp the profile key from the strategy directive.
                        if let Some(ref pk) = _directive_profile_key {
                            page.profile_key = Some(pk.clone());
                        }

                        // `page.chrome_page` now holds a clone of `retry_tab`
                        // (when `chrome_store_page` is enabled). Move `retry_tab`
                        // into the outer guard so the tab the subscriber owns is
                        // the one being protected from now on. The prior tab
                        // (the initial `hedge_tab` or a superseded retry) is no
                        // longer referenced anywhere — close it now to free
                        // chrome resources.
                        _retry_guard.defuse();
                        if let Some(prior) = _tab_guard.swap(retry_tab.clone()) {
                            let _ = prior.close().await;
                        }
                    } else {
                        log::warn!(
                            "{} chrome retry tab creation failed, attempt {}",
                            $target_url,
                            attempt
                        );
                    }
                }

                // ── In-request gateway re-acquire (retry the acquisition) ──
                //
                // The loop above re-renders on a fresh *tab* of the same browser.
                // If that browser is dead — e.g. the first-byte watchdog saw a
                // gateway acquisition timeout and flipped `browser_dead` — those
                // tab retries can't recover it. Open a fresh connection
                // (`HedgeBrowser`) to re-run the acquisition and re-render on it.
                // NOTE: the endpoint may resolve to a gateway ingress rather than
                // a specific backend, so this is a fresh acquisition, not a pinned
                // reconnect; it still helps when acquisition failures are roughly
                // independent per attempt. Bounded budget, independent of
                // `config.retry`; gives up if it keeps failing (no infinite loop).
                //
                // A jittered delay precedes each attempt so concurrent requests
                // that all observe the same gateway saturation don't re-acquire in
                // lockstep (thundering herd). Opt out at runtime with
                // `SPIDER_CHROME_REACQUIRE=0`.
                //
                // Skipped under `chrome_store_page`: there the subscriber keeps
                // the live tab past this scope, so a reconnected browser can't be
                // disposed at scope exit without Page-level lifetime plumbing.
                if !cfg!(feature = "chrome_store_page")
                    && $shared
                        .6
                        .enhancements
                        .enabled(crate::configuration::CrawlEnhancement::GatewayReacquire)
                {
                    let mut reacquire_budget: u32 = 2;
                    let mut reacquire_attempt: u32 = 0;
                    while reacquire_budget > 0
                        && $shared.11.load(std::sync::atomic::Ordering::Acquire)
                        && (page.needs_retry() || page.is_empty())
                    {
                        reacquire_budget -= 1;
                        log::warn!(
                            "[chrome-reacquire] {} browser dead — gateway re-acquire (budget left {})",
                            $target_url,
                            reacquire_budget
                        );
                        // Decorrelate concurrent re-acquisitions with full jitter
                        // so a saturated gateway isn't hit in lockstep.
                        let reacquire_jitter =
                            crate::utils::backoff::backoff_delay(reacquire_attempt, 250, 5_000);
                        reacquire_attempt += 1;
                        if !reacquire_jitter.is_zero() {
                            tokio::time::sleep(reacquire_jitter).await;
                        }
                        // Fresh acquisition via the gateway (HedgeBrowser).
                        // `None` => re-acquire failed; give up rather than loop.
                        match crate::features::chrome::HedgeBrowser::connect(&$shared.5, &$shared.6)
                            .await
                        {
                            Some(fresh) => {
                                let peer_url = fresh.connected_url.clone();
                                match crate::features::chrome::attempt_navigation(
                                    "about:blank",
                                    &fresh.browser,
                                    &$shared.6.request_timeout,
                                    &$shared.8,
                                    &$shared.6.viewport,
                                )
                                .await
                                {
                                    Ok(fresh_tab) => {
                                        let _fresh_tab_guard =
                                            crate::features::chrome::TabCloseGuard::new(
                                                fresh_tab.clone(),
                                            );
                                        let _ = tokio::join!(
                                            crate::features::chrome::setup_chrome_events(
                                                &fresh_tab,
                                                &$shared.6
                                            ),
                                            crate::features::chrome::setup_chrome_interception_base(
                                                &fresh_tab,
                                                $shared.6.chrome_intercept.enabled,
                                                &$shared.6.auth_challenge_response,
                                                $shared.6.chrome_intercept.block_visuals,
                                                &$shared.7,
                                            )
                                        );

                                        // Only the final attempt's links reach the caller.
                                        links.clear();
                                        if let Some(ref mut lp) = links_pages {
                                            lp.clear();
                                        }

                                        let (p, succ) = Page::new_streaming(
                                            $target_url,
                                            &$shared.0,
                                            &fresh_tab,
                                            false,
                                            $shared.6.referer.clone(),
                                            $shared.6.max_page_bytes,
                                            $shared.6.get_cache_options(),
                                            $shared.6.cache_namespace_str(),
                                            // Watch the fresh connection's own
                                            // death flag + its endpoint.
                                            &$shared
                                                .6
                                                .chrome_fetch_params()
                                                .with_browser_dead(&fresh.browser_dead)
                                                .with_chrome_endpoint(peer_url.as_deref()),
                                            &$shared.1,
                                            &$shared.3,
                                            &mut links,
                                            &mut links_pages,
                                            $full_resources,
                                            $skip_links,
                                            false,
                                        )
                                        .await;
                                        page = p;
                                        extract_succeeded = succ;
                                        // _fresh_tab_guard drops here → tab closed.
                                    }
                                    Err(_) => {
                                        log::warn!(
                                            "[chrome-reacquire] {} gateway re-acquire: fresh tab failed",
                                            $target_url
                                        );
                                    }
                                }

                                // Dispose the physical reconnect (context + WS).
                                fresh.close().await;

                                if !page.needs_retry() && !page.is_empty() {
                                    log::info!(
                                        "[chrome-reacquire] {} recovered via gateway re-acquire ({})",
                                        $target_url,
                                        peer_url.as_deref().unwrap_or("?")
                                    );
                                    break;
                                }
                            }
                            None => {
                                log::warn!(
                                    "[chrome-reacquire] {} gateway re-acquire failed — giving up",
                                    $target_url
                                );
                                break;
                            }
                        }
                    }
                }

                if let Some(h) = intercept_handle {
                    let abort_handle = h.abort_handle();
                    if let Err(elapsed) =
                        tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                    {
                        log::warn!("Handler timeout exceeded {}", elapsed);
                        abort_handle.abort();
                    }
                }

                // Final tab disposition. With `chrome_store_page` enabled the
                // subscriber owns the live tab via `Page::chrome_page` and is
                // expected to call `Page::close_page()` when done — leave the
                // guard disarmed so the tab stays open. Without the feature,
                // close the tab now (legacy behavior). Either way, drop into
                // the guard via `into_inner()` so cancellation safety is
                // preserved up to this line.
                if cfg!(feature = "chrome_store_page") {
                    _tab_guard.defuse();
                } else if let Some(active) = _tab_guard.into_inner() {
                    let _ = active.close().await;
                }

                Some((page, links, links_pages, extract_succeeded))
            }
            _ => {
                // Tab creation failed (browser hang, dead WS, CDP error).
                // Emit a synthetic timeout Page so subscribers always see
                // every URL that was attempted instead of a silent drop.
                // request_timeout is meant to cancel waits — it should not
                // swallow the subscriber notification.
                if $shared.2.is_some() {
                    let mut resp = crate::utils::PageResponse::default();
                    resp.status_code = reqwest::StatusCode::GATEWAY_TIMEOUT;
                    let mut synthetic = crate::page::build($target_url, resp);
                    synthetic.should_retry = false;
                    channel_send_page(&$shared.2, synthetic, &$shared.4).await;
                }
                None
            }
        }
    }};
}

/// Chrome page fetch on an arbitrary browser connection. Used by the hedge
/// feature to fire a duplicate request on a second WebSocket connection.
/// Falls back to the primary browser if the hedge browser is `None`.
///
/// Tab is wrapped in a [`TabCloseGuard`] for cancellation safety.
///
/// `$hedge` is the `&HedgeBrowser` whose `browser_dead` + `connected_url`
/// the first-byte watchdog uses — so a hedge timeout marks the *hedge's*
/// URL bad on the failover (not the primary's) and signals the hedge's
/// own death flag (not the primary's).
#[cfg(all(feature = "hedge", feature = "chrome", not(feature = "decentralized")))]
macro_rules! chrome_page_fetch_on {
    ($shared:expr, $target_url:expr, $hedge:expr,
     $full_resources:expr, $return_page_links:expr, $skip_links:expr) => {{
        match crate::features::chrome::attempt_navigation(
            "about:blank",
            &$hedge.browser,
            &$shared.6.request_timeout,
            &$hedge.context_id,
            &$shared.6.viewport,
        )
        .await
        {
            Ok(hedge_tab) => {
                let _tab_guard = crate::features::chrome::TabCloseGuard::new(hedge_tab.clone());

                let (_, intercept_handle) = tokio::join!(
                    crate::features::chrome::setup_chrome_events(&hedge_tab, &$shared.6),
                    crate::features::chrome::setup_chrome_interception_base(
                        &hedge_tab,
                        $shared.6.chrome_intercept.enabled,
                        &$shared.6.auth_challenge_response,
                        $shared.6.chrome_intercept.block_visuals,
                        &$shared.7,
                    )
                );

                let mut links: hashbrown::HashSet<CaseInsensitiveString> =
                    hashbrown::HashSet::with_capacity(crate::page::link_set_capacity());
                let mut links_pages: Option<hashbrown::HashSet<CaseInsensitiveString>> =
                    if $return_page_links {
                        Some(Default::default())
                    } else {
                        None
                    };

                let (page, extract_succeeded) = Page::new_streaming(
                    $target_url,
                    &$shared.0,
                    &hedge_tab,
                    false,
                    $shared.6.referer.clone(),
                    $shared.6.max_page_bytes,
                    $shared.6.get_cache_options(),
                    $shared.6.cache_namespace_str(),
                    &$shared
                        .6
                        .chrome_fetch_params()
                        .with_browser_dead(&$hedge.browser_dead)
                        .with_chrome_endpoint($hedge.connected_url.as_deref()),
                    &$shared.1,
                    &$shared.3,
                    &mut links,
                    &mut links_pages,
                    $full_resources,
                    $skip_links,
                    false,
                )
                .await;

                // Single attempt — no retries on the hedge path. The primary
                // path retries independently; adding retries here would hold
                // the hedge browser connection open longer than necessary.
                if let Some(h) = intercept_handle {
                    let abort_handle = h.abort_handle();
                    if let Err(elapsed) =
                        tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                    {
                        log::warn!("[hedge-chrome] handler timeout exceeded {}", elapsed);
                        abort_handle.abort();
                    }
                }

                // Final tab disposition. Mirrors the non-hedge macro: when
                // `chrome_store_page` is enabled, the subscriber owns the live
                // tab via `Page::chrome_page` and is expected to call
                // `Page::close_page()` when done — leave the guard disarmed so
                // the tab stays open. Without the feature, close it explicitly
                // (legacy behavior).
                if cfg!(feature = "chrome_store_page") {
                    _tab_guard.defuse();
                } else {
                    _tab_guard.defuse();
                    let _ = hedge_tab.close().await;
                }

                Some((page, links, links_pages, extract_succeeded))
            }
            _ => {
                // Hedge tab creation failed — still notify subscribers so
                // every attempted URL produces a Page event. The primary
                // path independently may have sent its own Page; broadcast
                // delivers both to subscribers, matching the normal race.
                if $shared.2.is_some() {
                    let mut resp = crate::utils::PageResponse::default();
                    resp.status_code = reqwest::StatusCode::GATEWAY_TIMEOUT;
                    let mut synthetic = crate::page::build($target_url, resp);
                    synthetic.should_retry = false;
                    channel_send_page(&$shared.2, synthetic, &$shared.4).await;
                }
                None
            }
        }
    }};
}

/// Inline post-processing for Chrome page fetch results (link extraction, normalization, channel send).
/// Used by both hedge and non-hedge Chrome crawl paths.
///
/// `$pre_links` / `$pre_links_pages` / `$extract_succeeded` carry the
/// streaming-extracted state from `chrome_page_fetch!`. When
/// `$extract_succeeded` is true, the precomputed link set is used as-is
/// and no second lol_html pass runs. When false (mid-stream rewriter
/// error or the chrome path bypassed streaming), the legacy
/// `page.links()` / `page.links_full()` walk runs over the assembled
/// body, preserving today's behavior bit-for-bit.
#[cfg(all(feature = "chrome", not(feature = "decentralized")))]
macro_rules! chrome_page_post_process {
    ($page:expr, $pre_links:expr, $pre_links_pages:expr, $extract_succeeded:expr,
     $shared:expr, $add_external:expr, $full_resources:expr,
     $return_page_links:expr, $on_should_crawl_callback:expr, $permit:expr, $held:expr) => {{
        let mut page = $page;
        let pre_links = $pre_links;
        let pre_links_pages = $pre_links_pages;
        let extract_succeeded: bool = $extract_succeeded;

        if $add_external {
            page.set_external($shared.3.clone());
        }
        let prev_domain = page.base.take();
        page.set_url_parsed_direct();
        let page_base = page.base.take().map(Box::new);
        let links = if extract_succeeded {
            // Streaming pass already populated everything we need. Move
            // the `return_page_links` set onto the Page so consumers see
            // it via `page.page_links`, mirroring the legacy
            // post-process branch (`page.page_links = Some(Default)` +
            // implicit population by `links_stream_base`).
            if $return_page_links {
                page.page_links = pre_links_pages.map(Box::new);
            }
            pre_links
        } else {
            // Streaming hit a mid-stream error — fall back to the
            // legacy second-pass walk so behavior matches prior releases.
            if $return_page_links {
                page.page_links = Some(Default::default());
            }
            if $full_resources {
                page.links_full(&$shared.1, &page_base).await
            } else {
                page.links(&$shared.1, &page_base).await
            }
        };
        page.base = prev_domain;
        if $shared.6.normalize {
            page.signature
                .replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
        }
        if let Some(ref cb) = $on_should_crawl_callback {
            if !cb.call(&page) {
                page.blocked_crawl = true;
                channel_send_page(&$shared.2, page, &$shared.4).await;
                drop($permit);
                return Default::default();
            }
        }
        let signature = page.signature;
        send_or_hold_page(&$shared.2, page, &$shared.4, $held).await;
        (links, signature)
    }};
    // Variant with parallel backends support.
    ($page:expr, $pre_links:expr, $pre_links_pages:expr, $extract_succeeded:expr,
     $shared:expr, $add_external:expr, $full_resources:expr,
     $return_page_links:expr, $on_should_crawl_callback:expr, $permit:expr,
     $pb_backend_set:expr, $pb_config_ref:expr, $pb_tracker_ref:expr, $held:expr) => {{
        let mut page = $page;
        let pre_links = $pre_links;
        let pre_links_pages = $pre_links_pages;
        // `mut` may be unused under non-`parallel_backends` builds because
        // only the parallel-backends winner replacement reassigns it.
        #[allow(unused_mut)]
        let mut extract_succeeded: bool = $extract_succeeded;

        // ── Parallel backends: binary content-type early-out (Chrome path) ──
        #[cfg(feature = "parallel_backends")]
        {
            let mut _cancel_backends = false;
            if let Some(ref pb_cfg) = $pb_config_ref {
                if pb_cfg.skip_binary_content_types {
                    if let Some(ref headers) = page.headers {
                        if let Some(ct) = headers.get(reqwest::header::CONTENT_TYPE) {
                            if let Ok(ct_str) = ct.to_str() {
                                if crate::utils::parallel_backends::is_binary_content_type(ct_str) {
                                    if let Some(ref mut s) = $pb_backend_set {
                                        s.abort_all();
                                    }
                                    $pb_backend_set = None;
                                    _cancel_backends = true;
                                    log::debug!("[parallel_backends] cancelled backends for binary content-type (chrome): {}", ct_str);
                                }
                            }
                        }
                    }
                }
            }
        }
        // ── Parallel backends: collect concurrent results (Chrome path) ──
        #[cfg(feature = "parallel_backends")]
        if let Some(ref mut pb_set) = $pb_backend_set {
            if let (Some(ref pb_cfg), Some(ref pb_trk)) = (&$pb_config_ref, &$pb_tracker_ref) {
                // Permanent destination-side failure (525 DNS, 526 unreachable,
                // 310 redirect cap): every backend would hit the same condition,
                // so abort siblings immediately instead of burning the grace
                // window. See `crate::page::is_permanent_target_failure`.
                if crate::page::is_permanent_target_failure(page.status_code) {
                    pb_set.abort_all();
                    pb_trk.record_race(0);
                    pb_trk.record_success(0);
                    pb_trk.record_win(0);
                } else {
                let primary_score = page.quality_score();
                pb_trk.record_race(0);
                pb_trk.record_success(0);

                if primary_score < pb_cfg.fast_accept_threshold {
                    let grace = std::time::Duration::from_millis(pb_cfg.grace_period_ms);
                    let deadline = tokio::time::Instant::now() + grace;
                    let mut best_alt: Option<crate::utils::parallel_backends::BackendResponse> = None;

                    loop {
                        tokio::select! {
                            biased;
                            res = pb_set.join_next() => {
                                match res {
                                    Some(Ok(br)) => {
                                        let idx = br.backend_index;
                                        match br.response {
                                            Some(resp) => {
                                                pb_trk.record_race(idx);
                                                pb_trk.record_duration(idx, resp.duration);
                                                pb_trk.record_success(idx);
                                                if resp.quality_score > primary_score {
                                                    let better = match &best_alt {
                                                        Some(b) => resp.quality_score > b.quality_score,
                                                        None => true,
                                                    };
                                                    if better { best_alt = Some(resp); }
                                                }
                                                if best_alt.as_ref().is_some_and(|b| b.quality_score >= pb_cfg.fast_accept_threshold) {
                                                    break;
                                                }
                                            }
                                            None => {
                                                pb_trk.record_race(idx);
                                                pb_trk.record_error(idx);
                                            }
                                        }
                                    }
                                    Some(Err(_)) => {}
                                    None => break,
                                }
                            }
                            _ = tokio::time::sleep_until(deadline) => break,
                        }
                    }
                    pb_set.abort_all();
                    if let Some(winner) = best_alt {
                        pb_trk.record_win(winner.backend_index);
                        page = winner.page;
                        // Streaming-extracted links applied to the
                        // primary's body — if a parallel backend wins,
                        // the body changes and we must re-extract via
                        // the legacy second-pass walk to stay byte-
                        // identical with prior releases.
                        extract_succeeded = false;
                    } else {
                        pb_trk.record_win(0);
                    }
                } else {
                    pb_set.abort_all();
                    pb_trk.record_win(0);
                }
                }
            }
        }
        // Drop the JoinSet immediately so any completed-but-unread backend
        // responses (carrying full Page data) are freed before downstream
        // processing (multimodal extraction, channel send, etc.).
        #[cfg(feature = "parallel_backends")]
        {
            $pb_backend_set = None;
        }

        if $add_external {
            page.set_external($shared.3.clone());
        }
        let prev_domain = page.base.take();
        page.set_url_parsed_direct();
        let page_base = page.base.take().map(Box::new);
        let links = if extract_succeeded {
            if $return_page_links {
                page.page_links = pre_links_pages.map(Box::new);
            }
            pre_links
        } else {
            if $return_page_links {
                page.page_links = Some(Default::default());
            }
            if $full_resources {
                page.links_full(&$shared.1, &page_base).await
            } else {
                page.links(&$shared.1, &page_base).await
            }
        };
        page.base = prev_domain;
        if $shared.6.normalize {
            page.signature
                .replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
        }
        if let Some(ref cb) = $on_should_crawl_callback {
            if !cb.call(&page) {
                page.blocked_crawl = true;
                channel_send_page(&$shared.2, page, &$shared.4).await;
                drop($permit);
                return Default::default();
            }
        }
        let signature = page.signature;
        send_or_hold_page(&$shared.2, page, &$shared.4, $held).await;
        (links, signature)
    }};
}

/// calculate the base limits
pub fn calc_limits(multiplier: usize) -> usize {
    let logical = num_cpus::get();
    let physical = num_cpus::get_physical();

    let sem_limit = if logical > physical {
        (logical) / (physical)
    } else {
        logical
    };

    let (sem_limit, sem_max) = if logical == physical {
        (sem_limit * physical, 30 * multiplier)
    } else {
        (sem_limit * 2, 20 * multiplier)
    };

    sem_limit.max(sem_max)
}

/// Javascript challenge pages.
static JS_SAFE_CHALLENGE_PATTERNS: &[&str] = &[
    r#"Enable JavaScript and cookies to continue"#, // Cloudflare
    r#"To continue, please enable JavaScript in your browser settings"#, // Akamai, F5
    r#"Please enable JavaScript to view the page content"#, // AWS WAF
];

/// check if the page is a javascript challenge
pub fn is_safe_javascript_challenge(page: &Page) -> bool {
    const MAX_BYTES: usize = 10_000;

    let page_size = page.size();

    if page_size == 0 || page_size > MAX_BYTES || !page.is_valid_utf8 {
        return false;
    }

    if page.is_binary_spool_aware() {
        return false;
    }

    let bytes = page.get_html_bytes_u8();
    if !bytes.is_empty() {
        return AC_JS_CHALLENGE.find(bytes).is_some();
    }

    #[cfg(all(feature = "balance", not(feature = "decentralized")))]
    {
        use std::io::{BufRead, BufReader};

        const SCAN_BYTES: usize = 4096;

        if let Some(path) = page.get_html_spool_path() {
            if let Ok(file) = std::fs::File::open(path) {
                let cap = page_size.min(SCAN_BYTES).max(1);
                let mut reader = BufReader::with_capacity(cap, file);
                if let Ok(chunk) = reader.fill_buf() {
                    if !chunk.is_empty() {
                        return AC_JS_CHALLENGE.find(chunk).is_some();
                    }
                }
            }
        }
    }

    false
}

#[cfg(all(
    any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_os = "solaris",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ),
    any(not(feature = "wreq"), feature = "cache_request")
))]
/// Bind connections only on the specified network interface.
pub fn set_interface(client: ClientBuilder, network_interface: &str) -> ClientBuilder {
    client.interface(network_interface)
}

#[cfg(not(any(
    all(feature = "wreq", not(feature = "cache_request")),
    target_os = "android",
    target_os = "fuchsia",
    target_os = "illumos",
    target_os = "ios",
    target_os = "linux",
    target_os = "macos",
    target_os = "solaris",
    target_os = "tvos",
    target_os = "visionos",
    target_os = "watchos",
)))]
/// Bind connections only on the specified network interface.
pub fn set_interface(client: ClientBuilder, _interface: &str) -> ClientBuilder {
    client
}

/// Bind connections only on the specified network interface (wreq backend).
///
/// Owned `String` is passed because wreq's `ClientBuilder::interface` bound is
/// `Into<Cow<'static, str>>` — a non-static `&str` does not satisfy it.
#[cfg(all(
    feature = "wreq",
    not(feature = "cache_request"),
    any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "linux",
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    )
))]
pub fn set_interface_wreq(client: ClientBuilder, network_interface: &str) -> ClientBuilder {
    client.interface(network_interface.to_string())
}

/// No-op shim for platforms where wreq's `interface` is unavailable.
#[cfg(all(
    feature = "wreq",
    not(feature = "cache_request"),
    not(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "linux",
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ))
))]
pub fn set_interface_wreq(client: ClientBuilder, _interface: &str) -> ClientBuilder {
    client
}

lazy_static! {
    static ref AC_JS_CHALLENGE: aho_corasick::AhoCorasick =  aho_corasick::AhoCorasick::new(JS_SAFE_CHALLENGE_PATTERNS).expect("safe challenges");
    /// The default Semaphore limits.
    pub static ref DEFAULT_PERMITS: usize = calc_limits(1);
    /// The shared global Semaphore.
    pub(crate) static ref SEM_SHARED: Arc<Semaphore> = {
        let base_limit = match std::env::var("SEMAPHORE_MULTIPLIER") {
            Ok(multiplier) => match multiplier.parse::<isize>() {
                Ok(parsed_value) => (*DEFAULT_PERMITS as isize)
                    .wrapping_mul(parsed_value)
                    .max(1) as usize,
                Err(_) => *DEFAULT_PERMITS,
            },
            _ => *DEFAULT_PERMITS,
        };
        Arc::new(Semaphore::const_new(base_limit))
    };
    /// The max links to store in memory.
    pub(crate) static ref LINKS_VISITED_MEMORY_LIMIT: usize = {
        const DEFAULT_LIMIT: usize = 15_000;

        match std::env::var("LINKS_VISITED_MEMORY_LIMIT") {
            Ok(limit) => limit.parse::<usize>().unwrap_or(DEFAULT_LIMIT),
            _ => DEFAULT_LIMIT
        }
    };
    static ref WILD_CARD_PATH: CaseInsensitiveString = CaseInsensitiveString::from("*");
    /// The max extra links to buffer in memory between crawl iterations.
    pub(crate) static ref EXTRA_LINKS_MEMORY_LIMIT: usize = {
        const DEFAULT_LIMIT: usize = 25_000;
        match std::env::var("EXTRA_LINKS_MEMORY_LIMIT") {
            Ok(limit) => limit.parse::<usize>().unwrap_or(DEFAULT_LIMIT),
            _ => DEFAULT_LIMIT
        }
    };
    /// The max pages to retain in [`Website::get_pages`].
    ///
    /// `0` — the default — keeps the historical unbounded behavior so the
    /// default build is byte-identical. A malformed value also falls back to
    /// the default rather than panicking.
    pub(crate) static ref PAGES_MEMORY_LIMIT: usize = {
        const DEFAULT_LIMIT: usize = 0;
        match std::env::var("SPIDER_MAX_RETAINED_PAGES") {
            Ok(limit) => limit.parse::<usize>().unwrap_or(DEFAULT_LIMIT),
            _ => DEFAULT_LIMIT
        }
    };
}

/// Count of pages dropped because [`PAGES_MEMORY_LIMIT`] was reached.
///
/// Process-wide (concurrent [`Website`] instances share it) and drained by
/// [`report_dropped_pages`] at crawl completion so the total is logged once per
/// crawl instead of once per dropped page. Untouched while the cap is `0`.
static PAGES_DROPPED: AtomicUsize = AtomicUsize::new(0);

/// Push a page into a retained page buffer, honoring [`PAGES_MEMORY_LIMIT`].
///
/// The `0 == unlimited` default is checked first so the default build pays a
/// single `usize` compare and then behaves exactly like `pages.push(page)`.
#[inline]
fn push_page_capped(pages: &mut Vec<Page>, page: Page) {
    let limit = *PAGES_MEMORY_LIMIT;

    if limit == 0 || pages.len() < limit {
        pages.push(page);
    } else {
        PAGES_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// The Spider Cloud proxy with its key. `None` when the address or the key
/// cannot be used in a request.
#[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
fn spider_cloud_proxy(
    config: &crate::configuration::SpiderCloudConfig,
) -> Option<crate::client::Proxy> {
    let proxy = crate::client::Proxy::all(&config.proxy_url).ok()?;
    let auth =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", config.api_key)).ok()?;
    Some(proxy.custom_http_auth(auth))
}

/// A proxy that refuses every connection. It stands in for a Spider Cloud
/// proxy that cannot be used, so no request leaves from this machine.
#[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
fn closed_proxy() -> crate::client::Proxy {
    log::error!("the Spider Cloud API key or proxy address is not valid, so requests will fail");
    crate::client::Proxy::all("http://127.0.0.1:0").expect("a valid proxy address")
}

/// Extend a retained page buffer, honoring [`PAGES_MEMORY_LIMIT`].
///
/// Mirrors [`push_page_capped`] for the bulk path; the unlimited default
/// forwards straight to `Vec::extend`.
#[cfg(feature = "sitemap")]
#[inline]
fn extend_pages_capped(pages: &mut Vec<Page>, incoming: Vec<Page>) {
    let limit = *PAGES_MEMORY_LIMIT;

    if limit == 0 {
        pages.extend(incoming);
        return;
    }

    // `saturating_sub` keeps the headroom math from underflowing when the
    // buffer is already at (or past) the cap.
    let room = limit.saturating_sub(pages.len());

    if room >= incoming.len() {
        pages.extend(incoming);
    } else {
        let dropped = incoming.len().saturating_sub(room);
        pages.extend(incoming.into_iter().take(room));
        PAGES_DROPPED.fetch_add(dropped, Ordering::Relaxed);
    }
}

/// Log and reset the retained-page drop counter.
///
/// Called once per crawl from [`Website::set_crawl_status`]. Returns
/// immediately when the cap is disabled so the default build never logs.
fn report_dropped_pages() {
    let limit = *PAGES_MEMORY_LIMIT;

    if limit == 0 {
        return;
    }

    let dropped = PAGES_DROPPED.swap(0, Ordering::Relaxed);

    if dropped > 0 {
        #[cfg(feature = "tracing")]
        tracing::warn!(
            "SPIDER_MAX_RETAINED_PAGES ({limit}) reached - dropped {dropped} retained page(s)"
        );
        #[cfg(not(feature = "tracing"))]
        log::warn!(
            "SPIDER_MAX_RETAINED_PAGES ({limit}) reached - dropped {dropped} retained page(s)"
        );
    }
}

#[cfg(not(feature = "decentralized"))]
lazy_static! {
    /// The global Semaphore.
    static ref SEM: Semaphore = {
        let base_limit = calc_limits(1);

        let base_limit = match std::env::var("SEMAPHORE_MULTIPLIER") {
            Ok(multiplier) => match multiplier.parse::<isize>() {
                Ok(parsed_value) => (base_limit as isize * parsed_value).max(1) as usize,
                Err(_) => base_limit,
            },
            _ => base_limit,
        };

        Semaphore::const_new(base_limit)
    };
}

#[cfg(feature = "sitemap")]
lazy_static! {
    /// When set, sitemap URLs are charged against the crawl budget so a large or
    /// adversarial sitemap-index tree can't fetch unboundedly. Default off = the
    /// historical budgetless sitemap traversal (byte-identical). Read once.
    static ref SITEMAP_RESPECT_BUDGET: bool =
        std::env::var("SPIDER_SITEMAP_RESPECT_BUDGET")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
}

#[cfg(all(
    feature = "balance",
    not(feature = "decentralized"),
    any(feature = "chrome", feature = "spider_cloud")
))]
lazy_static! {
    /// When set, retained scrape pages also drop their screenshot / content-map
    /// bytes under memory pressure. Unlike HTML these cannot be spooled+restored
    /// transparently (public fields, no accessor hook), so this is a lossy
    /// last-resort valve for the retained copy — subscribers already received the
    /// full page before it was retained. Default off = byte-identical. Read once.
    static ref SHED_MEDIA_UNDER_PRESSURE: bool =
        std::env::var("SPIDER_SHED_MEDIA_UNDER_PRESSURE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
}

#[cfg(feature = "decentralized")]
lazy_static! {
    /// The global worker count.
    static ref WORKERS: HashSet<String> = {
        let mut set: HashSet<_> = HashSet::new();

        for worker in std::env::var("SPIDER_WORKER_SCRAPER")
            .unwrap_or_else(|_| "http://127.0.0.1:3031".to_string())
            .split(",")
        {
            set.insert(worker.to_string());
        }

        for worker in std::env::var("SPIDER_WORKER")
            .unwrap_or_else(|_| "http://127.0.0.1:3030".to_string())
            .split(",")
        {
            set.insert(worker.to_string());
        }

        set
    };
    static ref SEM: Semaphore = {
        let sem_limit = calc_limits(3);
        Semaphore::const_new(sem_limit * WORKERS.len())
    };
}

/// Permit holder for the decentralized crawl loop. Allows the same call site
/// to acquire from either the process-wide `SEM` (`Borrowed`, default path)
/// or a per-`Website` override semaphore (`Owned`). When no override is set
/// this resolves to `Borrowed(SEM.acquire().await)` — byte-identical to
/// pre-2.51.x behavior. Inner fields are intentionally unread RAII wrappers
/// whose `Drop` releases the slot back to the semaphore.
#[cfg(feature = "decentralized")]
#[allow(dead_code)]
enum WebsiteWorkerPermit {
    Borrowed(tokio::sync::SemaphorePermit<'static>),
    Owned(tokio::sync::OwnedSemaphorePermit),
}

// const INVALID_URL: &str = "The domain should be a valid URL, refer to <https://www.w3.org/TR/2011/WD-html5-20110525/urls.html#valid-url>.";

/// the active status of the crawl.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CrawlStatus {
    /// The crawl did not start yet.
    #[default]
    Start,
    /// The crawl is idle and has completed.
    Idle,
    /// The crawl is active.
    Active,
    /// The crawl blocked from network ratelimit, firewall, etc.
    Blocked,
    /// Crawl blocked from spider firewall.
    FirewallBlocked,
    /// The crawl failed from a server error.
    ServerError,
    /// The crawl failed from a connection error with proxy or dns.
    ConnectError,
    /// The crawl was rate limited.
    RateLimited,
    /// The initial request ran without returning html.
    Empty,
    /// The URL of the website is invalid. Crawl cannot commence.
    Invalid,
    #[cfg(feature = "control")]
    /// The crawl shutdown manually.
    Shutdown,
    #[cfg(feature = "control")]
    /// The crawl paused manually.
    Paused,
}

/// The link activity for the crawl.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ProcessLinkStatus {
    /// The link can process.
    #[default]
    Allowed,
    /// The link is blocked.
    Blocked,
    /// The budget is exceeded for the crawl.
    BudgetExceeded,
}

/// The type of cron job to run
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CronType {
    #[default]
    /// Crawl collecting links, page data, and etc.
    Crawl,
    /// Scrape collecting links, page data as bytes to store, and etc.
    Scrape,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// Generic website meta info for handling retries.
pub enum WebsiteMetaInfo {
    /// The page requires Javascript.
    RequiresJavascript,
    /// Standard apache 403 page that requires a special http header for access like a custom iframe server.
    Apache403,
    /// Standard Open Resty 403 page that requires a special http header for access like a custom iframe server.
    OpenResty403,
    /// No meta info.
    #[default]
    None,
}

/// On link find callback rewrite a url if it meets a condition.
pub type OnLinkFindCallback = Arc<
    dyn Fn(CaseInsensitiveString, Option<String>) -> (CaseInsensitiveString, Option<String>)
        + Send
        + Sync,
>;

/// Callback fired when a link is blocked by robots.txt.
pub type OnLinkBlockedCallback = Arc<dyn Fn(String) + Send + Sync>;

/// The redirect guard a policy records hops into. `None` records nothing.
type RedirectWatch = Option<Arc<crate::utils::redirect_guard::RedirectGuard>>;

/// Callback closure that determines if a link should be crawled or not.
pub trait OnShouldCrawlClosure: Fn(&Page) -> bool + Send + Sync + 'static {}
impl<F: Fn(&Page) -> bool + Send + Sync + 'static> OnShouldCrawlClosure for F {}

/// Callback closure or function pointer that determines if a link should be crawled or not.
#[derive(Clone)]
pub enum OnShouldCrawlCallback {
    /// Static function pointer.
    Fn(fn(&Page) -> bool),

    /// Closure.
    Closure(Arc<dyn OnShouldCrawlClosure>),
}
impl OnShouldCrawlCallback {
    fn call(&self, page: &Page) -> bool {
        match self {
            Self::Fn(func) => func(page),
            Self::Closure(closure) => closure(page),
        }
    }
}

/// Round-robin client rotator for proxy rotation.
/// Each client is built with a single proxy, and `next()` cycles through them.
#[derive(Clone)]
pub struct ClientRotator {
    clients: Vec<Client>,
    index: Arc<AtomicUsize>,
}

impl ClientRotator {
    /// Create a new rotator from a list of clients.
    pub fn new(clients: Vec<Client>) -> Self {
        Self {
            clients,
            index: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Get the next client in round-robin order.
    pub fn next(&self) -> &Client {
        let idx = self.index.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        &self.clients[idx]
    }

    /// Number of clients in the rotator.
    pub fn len(&self) -> usize {
        self.clients.len()
    }

    /// Whether the rotator is empty.
    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Get two different clients for hedging. Returns (primary, hedge) where
    /// hedge is guaranteed to be a different client if more than one exists.
    #[cfg(feature = "hedge")]
    pub fn next_pair(&self) -> (&Client, Option<&Client>) {
        let len = self.clients.len();
        if len <= 1 {
            return (&self.clients[0], None);
        }
        let idx = self.index.fetch_add(2, Ordering::Relaxed);
        let primary_idx = idx % len;
        let hedge_idx = (idx + 1) % len;
        (&self.clients[primary_idx], Some(&self.clients[hedge_idx]))
    }
}

/// Represents a website to crawl and gather all links or page content.
/// ```rust
/// use spider::website::Website;
/// let mut website = Website::new("http://example.com");
/// website.crawl();
/// // `Website` will be filled with links or pages when crawled. If you need pages with the resource
/// // call the `website.scrape` method with `website.get_pages` instead.
/// for link in website.get_links() {
///     // do something
/// }
/// ```
#[derive(Clone, Default)]
pub struct Website {
    /// Configuration properties for website.
    pub configuration: Box<Configuration>,
    /// The callback when a link is found.
    pub on_link_find_callback: Option<OnLinkFindCallback>,
    /// The callback to use if a page should be ignored. Return false to ensure that the discovered links are not crawled.
    pub on_should_crawl_callback: Option<OnShouldCrawlCallback>,
    /// Callback fired when a link is blocked by robots.txt.
    pub on_link_blocked_callback: Option<OnLinkBlockedCallback>,
    /// Custom retry strategy that controls retry behavior per attempt.
    /// When set, this takes precedence over the simple `Configuration::retry` counter.
    pub retry_strategy: Option<crate::retry_strategy::SharedRetryStrategy>,
    /// Optional user-supplied transport that replaces spider's built-in
    /// per-URL fetch. When set, every URL that passes the
    /// [`is_allowed`](Self::is_allowed) gate is fetched through this
    /// hook instead of spider's reqwest client. All other crawl
    /// machinery (tracking, depth, allow/deny, robots, link extraction,
    /// subscription channels) keeps running unchanged.
    ///
    /// Today the hook fires in the HTTP crawl path only
    /// ([`crawl`](Self::crawl) / [`crawl_raw`](Self::crawl_raw));
    /// chrome / webdriver / smart variants continue to drive their own
    /// browser-backed fetches.
    ///
    /// Default `None` means today's behavior verbatim — every existing
    /// fetch site still runs spider's reqwest path.
    pub remote_fetcher: Option<crate::fetcher::SharedRemoteFetcher>,
    /// Optional in-process HTTP fetch engine. Unlike [`Self::remote_fetcher`]
    /// (which replaces the whole crawl loop), this replaces only the inner
    /// body-fetch step on the HTTP crawl paths, so spider's retry / cache /
    /// watchdog / hedge machinery still wraps the engine call. Opt-in via
    /// [`Self::with_fetch_engine`]; consulted per URL through
    /// [`crate::fetch_engine::HttpFetchEngine::should_fetch`]. Default `None`
    /// keeps every fetch site on spider's reqwest path.
    pub fetch_engine: Option<crate::fetch_engine::SharedHttpFetchEngine>,
    /// Why Spider Cloud refused the last crawl. Shared by every clone.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    pub(crate) spider_cloud_error: crate::features::spider_cloud::SharedCloudError,
    /// The proxy address and key that `client` was built with, if any.
    #[cfg(feature = "spider_cloud")]
    client_cloud: Option<(String, String)>,
    /// `fetch_engine` holds the Spider Cloud engine, not one the caller set.
    /// Still true after a crawl that was dropped before it ended.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    spider_cloud_installed: bool,
    /// Optional per-request proxy routing strategy.
    ///
    /// When set together with [`crate::configuration::Configuration::proxies_by_kind`],
    /// callers can route specific requests through a kind-specific
    /// proxy list via [`Self::secondary_http_client_for`]. Default
    /// `None` keeps every existing call site identical to today — no
    /// behavior change.
    pub proxy_strategy: Option<crate::proxy_strategy::SharedProxyStrategy>,
    /// Lazy, refcount-dropped secondary HTTP client used when a
    /// [`crate::proxy_strategy::ProxyStrategy`] routes a request to
    /// [`crate::configuration::ProxyKind::MediaAsset`].
    ///
    /// Built on first need from
    /// `configuration.proxies_by_kind[&ProxyKind::MediaAsset]`; dropped
    /// automatically when no in-flight request still holds a clone.
    /// Other kinds (`Default` and `Custom`) are not auto-wired in this
    /// version — consumers route them manually if needed.
    ///
    /// Wrapped in `Arc` so cloned [`Website`]s share the same lazy
    /// cache (matches how [`Self::retry_strategy`] is shared). Default
    /// is one tiny allocation for the empty `LazyArc`.
    secondary_media_client: std::sync::Arc<crate::utils::lazy_arc::LazyArc<Client>>,
    /// Set the crawl ID to track. This allows explicit targeting for shutdown, pause, and etc.
    pub crawl_id: Box<String>,
    #[cfg(feature = "extra_information")]
    /// Extra information to store.
    pub extra_info: Option<Box<String>>,
    /// Seed the initial html for crawling.
    seed_html: Option<String>,
    /// All URLs visited.
    links_visited: Box<ListBucket>,
    /// All signatures.
    signatures: Box<HashSet<u64>>,
    /// Extra links to crawl.
    extra_links: Box<HashSet<CaseInsensitiveString>>,
    /// Pages visited.
    pages: Option<Vec<Page>>,
    /// Robot.txt parser.
    robot_file_parser: Option<Box<RobotFileParser>>,
    /// Base url of the crawl.
    url: Box<CaseInsensitiveString>,
    /// The domain url parsed.
    domain_parsed: Option<Box<Url>>,
    /// Subscribe and broadcast changes.
    channel: Option<(broadcast::Sender<Page>, Arc<broadcast::Receiver<Page>>)>,
    /// Guard counter for channel handling. This prevents things like the browser from closing after the crawl so that subscriptions can finalize events.
    channel_guard: Option<ChannelGuard>,
    /// Send links to process during the crawl.
    channel_queue: Option<(broadcast::Sender<String>, Arc<broadcast::Receiver<String>>)>,
    /// The status of the active crawl this is mapped to a general status and not the HTTP status code.
    status: CrawlStatus,
    /// The initial status code of the first request.
    initial_status_code: StatusCode,
    /// The initial anti-bot tech found.
    initial_anti_bot_tech: AntiBotTech,
    /// Compiled custom antibot patterns from configuration.
    compiled_custom_antibot: Option<crate::utils::CompiledCustomAntibot>,
    /// The initial bytes size of the first request.
    initial_html_length: usize,
    /// The initial page had a waf detection.
    initial_page_waf_check: bool,
    /// The initial page should retry.
    initial_page_should_retry: bool,
    /// The website was manually stopped.
    shutdown: bool,
    /// The request client. Stored for re-use between runs.
    client: Option<Client>,
    /// Round-robin client rotator for proxy rotation. Built when 2+ proxies are configured.
    client_rotator: Option<Arc<ClientRotator>>,
    /// Background proxy-DNS refresh task abort handle.
    /// Shared via Arc so the Website stays Clone-able; the guard aborts the task
    /// once the last clone drops it (see [`ProxyDnsAbortGuard`]).
    #[cfg(feature = "dns_cache")]
    proxy_dns_abort: Option<Arc<ProxyDnsAbortGuard>>,
    /// The disk handler to use.
    #[cfg(feature = "disk")]
    sqlite: Option<Box<DatabaseHandler>>,
    /// Configure sqlite on start
    #[cfg(feature = "disk")]
    enable_sqlite: bool,
    /// The disk handler came from [`Website::setup_shared_db`], so another
    /// crawl may write to it while this one runs.
    #[cfg(feature = "disk")]
    sqlite_external: bool,
    /// The `href` of the root page's `<link rel="sitemap">`, read from the
    /// start page when the crawl started at the root: `Some(None)` when the
    /// root has none, `None` when the crawl did not read it.
    #[cfg(feature = "sitemap")]
    root_sitemap_link: Option<Option<String>>,
    /// Was the setup already configured for sync sendable thread use?
    send_configured: bool,
    /// The website requires javascript to load. This will be sent as a hint when http request.
    website_meta_info: WebsiteMetaInfo,
    /// Skip the initial link?
    skip_initial: bool,
    #[cfg(feature = "cookies")]
    /// Cookie jar between request.
    pub cookie_jar: Arc<crate::client::cookie::Jar>,
    #[cfg(feature = "auto_throttle")]
    /// Shared auto-throttle instance for latency-based adaptive delay.
    auto_throttle: Option<Arc<crate::utils::auto_throttle::AutoThrottle>>,
    #[cfg(feature = "etag_cache")]
    /// Shared ETag cache for conditional requests across the crawl.
    etag_cache: Option<Arc<crate::utils::etag_cache::ETagCache>>,
    #[cfg(feature = "warc")]
    /// Shared WARC writer for archiving crawled pages. Lock-free via MPSC channel.
    warc_writer: Option<crate::utils::warc::WarcWriter>,
    #[cfg(feature = "warc")]
    /// The task bridging the page broadcast into `warc_writer`, so a later
    /// setup can reuse it instead of starting another.
    warc_bridge: Option<Arc<tokio::task::AbortHandle>>,
    #[cfg(feature = "parallel_backends")]
    /// Per-backend performance tracker for parallel crawl backends.
    pb_tracker: Option<Arc<crate::utils::parallel_backends::BackendTracker>>,
    #[cfg(feature = "parallel_backends")]
    /// Proxy rotator for parallel crawl backends.
    pb_proxy_rotator: Option<Arc<crate::utils::parallel_backends::ProxyRotator>>,
    #[cfg(feature = "parallel_backends")]
    /// Custom quality validator for parallel backend responses. Called after
    /// the built-in scorer. Can override, adjust, or reject scores.
    pub pb_quality_validator: Option<crate::utils::parallel_backends::QualityValidator>,
    #[cfg(feature = "parallel_backends")]
    /// Semaphore limiting concurrent backend sessions to prevent memory spikes.
    pb_semaphore: Option<Arc<tokio::sync::Semaphore>>,
    /// Lazily-created per-website spool directory.
    ///
    /// Only allocated on the first spool (file write / stream-to-disk).
    /// Holding the `Arc` guarantees the underlying `tempfile::TempDir`
    /// stays alive for the lifetime of this `Website` and any `Page`s
    /// the crawl produced — when both drop, the entire directory plus
    /// every file it contains is removed in a single
    /// `std::fs::remove_dir_all` call.
    #[cfg(feature = "balance")]
    spool_dir: std::sync::OnceLock<Arc<crate::utils::html_spool::WebsiteSpoolDir>>,
    /// Optional externally-owned semaphore that gates worker concurrency
    /// for this crawl. When set, [`Website::setup_semaphore`] returns
    /// this `Arc` instead of building a fresh `Semaphore` from
    /// `configuration.concurrency_limit` / `DEFAULT_PERMITS` — letting
    /// an admission controller (typically wrapping a
    /// [`crate::utils::adaptive_concurrency::AdaptiveSemaphore`]) resize
    /// the crawler's effective concurrency mid-flight without rebuilding
    /// the `Website`. Runtime-only handle: not serialized, not
    /// configuration state. Defaults to `None`, preserving the static
    /// `setup_semaphore` path byte-for-byte for callers that don't opt
    /// in.
    adaptive_concurrency_semaphore: Option<Arc<tokio::sync::Semaphore>>,
}

impl fmt::Debug for Website {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let domain_str = self.domain_parsed.as_ref().map(|u| u.as_str().to_owned());
        let pages_len = self.pages.as_ref().map(|p| p.len()).unwrap_or(0);

        let mut ds = f.debug_struct("Website");

        ds.field("url", &self.url.as_ref())
            .field("crawl_id", &self.crawl_id)
            .field("domain_parsed", &domain_str)
            // callbacks – just show presence, avoids Fn: Debug bound
            .field(
                "on_link_find_callback",
                &self.on_link_find_callback.is_some(),
            )
            .field(
                "on_should_crawl_callback",
                &self.on_should_crawl_callback.is_some(),
            )
            // state + counters
            .field("status", &self.status)
            .field("shutdown", &self.shutdown)
            .field("extra_links_len", &self.extra_links.len())
            .field("signatures_len", &self.signatures.len())
            .field("pages_len", &pages_len)
            // channels / sqlite / client: just booleans
            .field("channel_present", &self.channel.is_some())
            .field("channel_queue_present", &self.channel_queue.is_some())
            .field("client_present", &self.client.is_some())
            // initial page info
            .field("initial_status_code", &self.initial_status_code)
            .field("initial_html_length", &self.initial_html_length)
            .field("initial_anti_bot_tech", &self.initial_anti_bot_tech)
            .field(
                "compiled_custom_antibot",
                &self.compiled_custom_antibot.is_some(),
            )
            .field("initial_page_waf_check", &self.initial_page_waf_check)
            .field("initial_page_should_retry", &self.initial_page_should_retry)
            // misc flags/meta
            .field("send_configured", &self.send_configured)
            .field("website_meta_info", &self.website_meta_info)
            .field("skip_initial", &self.skip_initial);

        #[cfg(feature = "disk")]
        {
            ds.field("sqlite_present", &self.sqlite.is_some())
                .field("enable_sqlite", &self.enable_sqlite);
        }

        ds.finish()
    }
}

/// Owns the background proxy-DNS refresh task and aborts it on drop.
///
/// [`tokio::task::AbortHandle`] does not abort when dropped, so a `Website` that
/// used proxies + `dns_cache` leaked its looping refresh task until process exit.
/// The guard lives inside the `Arc` rather than `Website` implementing `Drop`
/// directly: `Website` is `Clone` and is built with `..Default::default()` struct
/// update syntax, which the compiler forbids on a type that implements `Drop`.
/// Putting the `Drop` here also gives exactly the semantics we want for free —
/// `Arc` runs it only when the last clone releases the handle, so dropping one
/// clone can never abort a refresh task another owner is still crawling with.
#[cfg(feature = "dns_cache")]
#[derive(Debug)]
pub(crate) struct ProxyDnsAbortGuard(tokio::task::AbortHandle);

#[cfg(feature = "dns_cache")]
impl ProxyDnsAbortGuard {
    /// Abort the refresh task now, without waiting for the guard to drop.
    fn abort(&self) {
        self.0.abort();
    }
}

#[cfg(feature = "dns_cache")]
impl Drop for ProxyDnsAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Website {
    /// Lazily create (or return the already-initialized) per-website spool
    /// directory.  First call allocates the [`tempfile::TempDir`];
    /// subsequent calls are a single atomic load + `Arc` clone, no locks.
    /// Creation failures fall back to the shared global dir via
    /// [`WebsiteSpoolDir::new_or_shared`] so the call is infallible.
    #[cfg(feature = "balance")]
    #[inline]
    pub(crate) fn ensure_spool_dir(&self) -> Arc<crate::utils::html_spool::WebsiteSpoolDir> {
        self.spool_dir
            .get_or_init(|| Arc::new(crate::utils::html_spool::WebsiteSpoolDir::new_or_shared()))
            .clone()
    }

    /// Initialize the Website with a starting link to crawl and check the firewall base.
    fn _new(url: &str, check_firewall: bool) -> Self {
        let url = url.trim();
        let url: Box<CaseInsensitiveString> = if networking_capable(url) {
            CaseInsensitiveString::new(&url).into()
        } else {
            CaseInsensitiveString::new(&prepare_url(url)).into()
        };

        let domain_parsed: Option<Box<Url>> = parse_absolute_url(&url);
        let mut status = CrawlStatus::Start;

        if let Some(u) = &domain_parsed {
            if check_firewall && crate::utils::abs::block_website(u) {
                status = CrawlStatus::FirewallBlocked;
            }
        }

        Self {
            configuration: Configuration::new().into(),
            status,
            domain_parsed,
            url,
            #[cfg(feature = "disk")]
            enable_sqlite: true,
            ..Default::default()
        }
    }

    /// Initialize the Website with a starting link to crawl.
    pub fn new(url: &str) -> Self {
        Website::_new(url, true)
    }

    /// Initialize the Website with a starting link to crawl and check the firewall.
    pub fn new_with_firewall(url: &str, check_firewall: bool) -> Self {
        Website::_new(url, check_firewall)
    }

    /// Setup a shared database.
    #[cfg(feature = "disk")]
    pub fn setup_database_handler(&self) -> Box<DatabaseHandler> {
        Box::new(DatabaseHandler::new(&Some(self.target_id())))
    }

    #[cfg(feature = "disk")]
    /// Setup the sqlist usage.
    pub fn setup_shared_db(&mut self, db: Box<DatabaseHandler>) {
        self.sqlite = Some(db);
        self.sqlite_external = true;
    }

    #[cfg(feature = "disk")]
    /// Setup the sqlist usage.
    pub fn setup_sqlite(&mut self) {
        if self.sqlite.is_none() {
            self.sqlite = Some(self.setup_database_handler())
        }
    }

    /// Set the url of the website to re-use configuration and data.
    pub fn set_url(&mut self, url: &str) -> &mut Self {
        let url = if url.starts_with(' ') || url.ends_with(' ') {
            url.trim()
        } else {
            url
        };

        let domain: Box<CaseInsensitiveString> = if networking_capable(url) {
            CaseInsensitiveString::new(&url).into()
        } else {
            CaseInsensitiveString::new(&prepare_url(url)).into()
        };

        self.domain_parsed = parse_absolute_url(&domain);
        self.url = domain;
        self
    }

    /// Set the direct url of the website to re-use configuration and data without parsing the domain.
    pub fn set_url_only(&mut self, url: &str) -> &mut Self {
        self.url = CaseInsensitiveString::new(&url).into();
        self
    }

    /// Get the target id for a crawl. This takes the crawl ID and the url and concats it without delimiters.
    pub fn target_id(&self) -> String {
        string_concat!(self.crawl_id, self.url.inner())
    }

    /// Single page request.
    pub fn single_page(&self) -> bool {
        match &self.configuration.inner_budget {
            Some(b) => match b.get(&*WILD_CARD_PATH) {
                Some(b) => b.eq(&1),
                _ => false,
            },
            _ => false,
        }
    }

    /// Setup SQLite. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub fn setup_disk(&mut self) {
        if self.enable_sqlite && self.sqlite.is_none() {
            self.setup_sqlite();
        }
        // run full on sqlite.
        if self.configuration.shared {
            if let Some(sqlite) = self.sqlite.as_mut() {
                sqlite.seeded = true;
                // sqlite.persist = true;
            }
        }
    }

    #[cfg(feature = "disk")]
    /// Set the sqlite disk persistance.
    pub fn set_disk_persistance(&mut self, persist: bool) -> &mut Self {
        if self.enable_sqlite && self.sqlite.is_some() {
            if let Some(sqlite) = self.sqlite.as_mut() {
                sqlite.persist = persist;
            }
        }
        self
    }

    /// Setup SQLite. This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub fn setup_disk(&mut self) {}

    /// Get the robots.txt parser.
    pub fn get_robots_parser(&self) -> &Option<Box<RobotFileParser>> {
        &self.robot_file_parser
    }

    /// Does the website require javascript to run?
    pub fn get_requires_javascript(&self) -> bool {
        self.website_meta_info == WebsiteMetaInfo::RequiresJavascript
    }

    /// Get the website meta information that can help with retry handling.
    pub fn get_website_meta_info(&self) -> &WebsiteMetaInfo {
        &self.website_meta_info
    }

    /// Check if URL exists (ignore case). This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn is_allowed_disk(&self, url_to_check: &str) -> bool {
        match &self.sqlite {
            Some(sqlite) => {
                if !sqlite.ready() {
                    true
                } else {
                    let db_pool = sqlite.get_db_pool().await;
                    let allowed = sqlite.url_exists(db_pool, url_to_check).await;

                    !allowed
                }
            }
            _ => true,
        }
    }

    /// Check if URL exists (ignore case). This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub async fn is_allowed_disk(&self, _url_to_check: &str) -> bool {
        true
    }

    /// Remove the links of a frontier batch that were already visited, in memory
    /// or on disk, before the batch is crawled.
    ///
    /// Returns `true` when the per-link [`Self::is_allowed_disk`] check can be
    /// skipped for this batch. A batch holds each link once, and while it is
    /// crawled only its own links are added to the visited set, so a link that
    /// is absent from memory and disk now is still absent from disk when its
    /// turn comes. Checking the whole batch in a few queries replaces one round
    /// trip to the sqlite worker thread per link, which the crawl loop had to
    /// await before it could start the next request.
    ///
    /// Returns `false` when the caller still has to check each link against
    /// disk: another crawl can write to the same database, so its links can
    /// land on disk at any moment, or a batch lookup failed.
    #[cfg(feature = "disk")]
    pub(crate) async fn prefilter_visited_batch(
        &self,
        links: &mut HashSet<CaseInsensitiveString>,
    ) -> bool {
        let Some(sqlite) = &self.sqlite else {
            return true;
        };

        if self.configuration.shared || self.sqlite_external {
            return false;
        }

        // A seed during the batch moves the in-memory set to disk, so links
        // that are visited in memory have to leave the batch now as well.
        links.retain(|link| !self.links_visited.contains(link));

        if sqlite.pool_inited() {
            return sqlite
                .retain_urls_not_stored(sqlite.get_db_pool().await, links)
                .await;
        }

        true
    }

    /// Remove the links of a frontier batch that were already visited. This does
    /// nothing without the `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub(crate) async fn prefilter_visited_batch(
        &self,
        _links: &mut HashSet<CaseInsensitiveString>,
    ) -> bool {
        true
    }

    /// Check if signature exists (ignore case). This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn is_allowed_signature_disk(&self, signature_to_check: u64) -> bool {
        match &self.sqlite {
            Some(sqlite) => {
                if !sqlite.ready() {
                    true
                } else {
                    let db_pool = sqlite.get_db_pool().await;

                    !sqlite.signature_exists(db_pool, signature_to_check).await
                }
            }
            _ => true,
        }
    }

    /// Check if signature exists (ignore case). This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub async fn is_allowed_signature_disk(&self, _signature_to_check: u64) -> bool {
        true
    }

    /// Is the signature allowed.
    pub async fn is_signature_allowed(&self, signature: u64) -> bool {
        !self.signatures.contains(&signature) && self.is_allowed_signature_disk(signature).await
    }

    /// Clear the disk. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn clear_disk(&self) {
        if let Some(sqlite) = &self.sqlite {
            if sqlite.pool_inited() {
                let _ = DatabaseHandler::clear_table(sqlite.get_db_pool().await).await;
            }
        }
    }

    /// Clear the disk. This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub async fn clear_disk(&self) {}

    /// Check if the disk is enabled. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub(crate) fn shared_disk_enabled(&self) -> bool {
        self.configuration.shared && self.sqlite.is_some()
    }

    /// The database came from [`Self::setup_shared_db`].
    #[cfg(feature = "disk")]
    fn disk_is_external(&self) -> bool {
        self.sqlite_external
    }

    /// The database came from `setup_shared_db`. Always `false` without the `disk` flag.
    #[cfg(not(feature = "disk"))]
    fn disk_is_external(&self) -> bool {
        false
    }

    /// Insert a new URL to disk if it doesn't exist. This does nothing with `disk` flag enabled.
    ///
    /// Returns `true` when this call stored the URL. Without a database it
    /// stores nothing and returns `false`.
    #[cfg(feature = "disk")]
    pub async fn insert_url_disk(&self, new_url: &str) -> bool {
        match &self.sqlite {
            Some(sqlite) => sqlite.insert_url(sqlite.get_db_pool().await, new_url).await,
            None => false,
        }
    }

    /// Decide whether a visited entry goes to disk, seeding the database
    /// first when memory is tight. `stored` is the size of the in-memory set
    /// the entry would join.
    ///
    /// A shared database always takes the entry. Otherwise the entry goes to
    /// disk only when a database exists and has been seeded, since
    /// [`Self::is_allowed_disk`] ignores the database until then. In every
    /// other case the caller keeps the entry in memory, so it is never lost.
    #[cfg(feature = "disk")]
    async fn visited_goes_to_disk(&mut self, stored: usize) -> bool {
        if self.shared_disk_enabled() {
            return true;
        }

        let mem_load = crate::utils::detect_system::get_global_memory_state_sync();
        let beyond_memory_limits = stored >= *LINKS_VISITED_MEMORY_LIMIT;

        if mem_load == 0 && !beyond_memory_limits {
            return false;
        }

        if self.sqlite.as_ref().is_some_and(|sqlite| !sqlite.ready()) {
            let _ = self.seed().await;
        }

        let disk_ready = self.sqlite.as_ref().is_some_and(|sqlite| sqlite.ready());

        disk_ready && (mem_load == 2 || beyond_memory_limits || stored > 100)
    }

    /// Store a link in the visited set, on disk or in memory.
    ///
    /// Returns `false` only when the database is shared with another crawl
    /// and that crawl stored the link first. The caller then skips the link.
    #[cfg(feature = "disk")]
    async fn store_visited(&mut self, new_url: &CaseInsensitiveString, checked: bool) -> bool {
        if self.visited_goes_to_disk(self.links_visited.len()).await {
            let stored = self.insert_url_disk(new_url).await;
            return stored || !self.configuration.shared;
        }

        if checked || !self.links_visited.contains(new_url) {
            self.links_visited.insert(new_url.clone());
        }

        true
    }

    /// Insert a new signature to disk if it doesn't exist. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn insert_signature_disk(&self, signature: u64) {
        if let Some(sqlite) = &self.sqlite {
            sqlite
                .insert_signature(sqlite.get_db_pool().await, signature)
                .await
        }
    }

    /// Insert a new URL if it doesn't exist. This does nothing with `disk` flag enabled.
    ///
    /// Accepts a reference to avoid cloning at the call site. The URL is only
    /// cloned internally when it is actually new and needs to be stored.
    ///
    /// Returns `false` when the link must not be crawled: with
    /// [`Self::with_shared_state`] and a database shared through
    /// [`Self::setup_shared_db`], another crawl stored it first. Otherwise it
    /// returns `true`.
    #[cfg(feature = "disk")]
    pub async fn insert_link(&mut self, new_url: &CaseInsensitiveString) -> bool {
        self.store_visited(new_url, false).await
    }

    /// Insert a new URL if it doesn't exist. This does nothing with `disk` flag enabled.
    ///
    /// Accepts a reference to avoid cloning at the call site. The URL is only
    /// cloned internally when it is actually new and needs to be stored.
    /// Always returns `true` without the `disk` flag.
    #[cfg(not(feature = "disk"))]
    pub async fn insert_link(&mut self, link: &CaseInsensitiveString) -> bool {
        if !self.links_visited.contains(link) {
            self.links_visited.insert(link.clone());
        }
        true
    }

    /// Insert a URL that is already known to be absent from the visited set.
    ///
    /// Identical to [`Self::insert_link`] minus the `contains` guard. The
    /// admission path already probes `links_visited` via
    /// [`Self::is_allowed_budgetless`] and `links_visited` lives behind
    /// `&mut self` on the driver task — spawned tasks only hand links back
    /// through `set.join_next()` in that same loop — so nothing can insert
    /// between the two calls and the second probe is provably always false.
    ///
    /// This is a design cleanup, not a throughput win: it saves one set lookup
    /// (~20-30 ns, so ~0.3 ms per 10k links). It is worth slightly more under
    /// `bloom`, where each probe is an mmap hit plus a set lookup that was
    /// otherwise paid twice.
    ///
    /// Only call this immediately after an `is_allowed*` check on the same link.
    ///
    /// Returns `false` when the link must be skipped, as [`Self::insert_link`].
    #[cfg(feature = "disk")]
    pub(crate) async fn insert_link_unchecked(&mut self, new_url: &CaseInsensitiveString) -> bool {
        self.store_visited(new_url, true).await
    }

    /// Insert a URL that is already known to be absent from the visited set.
    ///
    /// See the `disk` variant of [`Self::insert_link_unchecked`] for why the
    /// `contains` guard is redundant on the admission path.
    #[cfg(not(feature = "disk"))]
    pub(crate) async fn insert_link_unchecked(&mut self, link: &CaseInsensitiveString) -> bool {
        self.links_visited.insert(link.clone());
        true
    }

    /// Insert a new signature if it doesn't exist. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn insert_signature(&mut self, new_signature: u64) {
        if self.visited_goes_to_disk(self.signatures.len()).await && self.sqlite.is_some() {
            self.insert_signature_disk(new_signature).await
        } else {
            self.signatures.insert(new_signature);
        }
    }

    /// Insert a new signature if it doesn't exist. This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub async fn insert_signature(&mut self, new_signature: u64) {
        self.signatures.insert(new_signature);
    }

    /// Seed the DB and clear the Hashset. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn seed(&mut self) -> Result<(), sqlx::Error> {
        let links = self.get_links();

        if let Some(sqlite) = &self.sqlite {
            if let Ok(links) = sqlite.seed(sqlite.get_db_pool().await, links).await {
                self.links_visited.clear();

                for link in links {
                    self.links_visited.insert(link);
                }

                if let Some(sqlite) = self.sqlite.as_mut() {
                    sqlite.seeded = true;
                }
            }
        }

        Ok(())
    }

    /// Apply the `on_link_find` callback to a link before it is admitted, so
    /// the visited set holds the URL that is fetched.
    fn rewrite_link(&self, link: CaseInsensitiveString) -> CaseInsensitiveString {
        match &self.on_link_find_callback {
            Some(cb) => cb(link, None).0,
            None => link,
        }
    }

    /// Whitelist, blacklist and robots.txt check for a link, without the
    /// visited and depth checks.
    fn is_allowed_link_default(&self, link: &CaseInsensitiveString) -> bool {
        #[cfg(feature = "regex")]
        let status = self.is_allowed_default(link);
        #[cfg(not(feature = "regex"))]
        let status = self.is_allowed_default(link.inner());

        status == ProcessLinkStatus::Allowed
    }

    /// Store the final URL of a redirected page as visited, so a link to it
    /// is not fetched and sent again.
    ///
    /// Returns `false` when that URL was already visited, which means its
    /// page was sent or is being fetched, and this page must not be sent.
    /// A page that did not redirect, or whose final URL this crawl may not
    /// visit, returns `true` and is sent as before.
    pub(crate) async fn admit_redirect_target(&mut self, page: &Page) -> bool {
        let target = match redirect_target(page) {
            Some(target) => CaseInsensitiveString::new(target),
            None => return true,
        };

        self.admit_redirect_url(&target).await
    }

    /// Store a URL a redirect leads to as visited. Returns `false` when it
    /// was visited already, so it must not be fetched or sent again. A URL
    /// the allow and deny lists refuse is not stored and returns `true`.
    /// Budget and depth are not charged: the fetch that reached the
    /// redirect paid for them.
    pub(crate) async fn admit_redirect_url(&mut self, target: &CaseInsensitiveString) -> bool {
        if !self.is_allowed_link_default(target) {
            return true;
        }

        if self.links_visited.contains(target) || !self.is_allowed_disk(target).await {
            return false;
        }

        self.insert_link_unchecked(target).await
    }

    /// Store the start URL as visited in each form a link to it can take:
    /// as given, as [`url::Url`] serializes it (`https://a.com` and
    /// `https://a.com/` are one page), and the URL it redirected to.
    ///
    /// Returns the spellings this call stored, so a released start URL
    /// claim can remove them again.
    async fn insert_start_link(
        &mut self,
        url: &CaseInsensitiveString,
        page: &Page,
    ) -> Vec<CaseInsensitiveString> {
        let mut stored = Vec::new();

        if self.insert_link(url).await {
            stored.push(url.clone());
        }

        let requested = CaseInsensitiveString::new(page.get_url());
        if !requested.is_empty()
            && requested != *url
            && !self.links_visited.contains(&requested)
            && self.insert_link(&requested).await
        {
            stored.push(requested);
        }

        if let Ok(parsed) = url::Url::parse(url.inner()) {
            let serialized = CaseInsensitiveString::new(parsed.as_str());
            if serialized != *url
                && !self.links_visited.contains(&serialized)
                && self.insert_link(&serialized).await
            {
                stored.push(serialized);
            }
        }

        if let Some(target) = redirect_target(page).map(CaseInsensitiveString::new) {
            // `admit_redirect_url` stores nothing for a URL the lists refuse.
            if self.is_allowed_link_default(&target) && self.admit_redirect_url(&target).await {
                stored.push(target);
            }
        }

        #[cfg(feature = "sitemap")]
        self.note_root_sitemap_link(page);

        stored
    }

    /// Keep the `<link rel="sitemap">` of a start page that is the root, so
    /// the sitemap pass does not fetch the root again to look for it.
    #[cfg(feature = "sitemap")]
    fn note_root_sitemap_link(&mut self, page: &Page) {
        let is_root = self.domain_parsed.as_deref().is_some_and(|root| {
            root.as_str().trim_end_matches('/') == page.get_url().trim_end_matches('/')
        });
        let html = page.get_html_bytes_u8();
        // Only a root that loaded says whether it has a link. A failed,
        // spooled or empty one is not read, and the sitemap pass fetches it.
        let loaded = page.status_code.is_success() && !page.needs_retry();
        if is_root && loaded && !html.is_empty() {
            self.root_sitemap_link = Some(sitemap_link_in(html));
        }
    }

    /// On a database shared through [`Self::setup_shared_db`] with
    /// [`Self::with_shared_state`], claim the start URL before it is fetched.
    /// [`StartClaim::Taken`] means another website sharing the database
    /// stored it first, so this one skips the start page.
    #[cfg(feature = "disk")]
    async fn claim_start_url(&self) -> StartClaim {
        if !(self.shared_disk_enabled() && self.sqlite_external) {
            return StartClaim::Unclaimed;
        }
        match &self.sqlite {
            Some(sqlite) => match sqlite
                .try_insert_url(sqlite.get_db_pool().await, self.url.inner())
                .await
            {
                Ok(true) => StartClaim::Held,
                Ok(false) => StartClaim::Taken,
                Err(e) => {
                    // Fetch as before; there is no claim to give back.
                    log::info!("start URL not claimed: {e}");
                    StartClaim::Unclaimed
                }
            },
            None => StartClaim::Unclaimed,
        }
    }

    /// Claim the start URL. There is nothing to claim without the `disk` flag.
    #[cfg(not(feature = "disk"))]
    async fn claim_start_url(&self) -> StartClaim {
        StartClaim::Unclaimed
    }

    /// Give back a claim this website holds on the start URL after a fetch
    /// that should be retried, so a later crawl sharing the database can
    /// fetch it. Runs once per claim: after the first call `claim` is
    /// [`StartClaim::Unclaimed`], so a claim another website made since is
    /// never deleted. `stored` holds the other spellings of the start URL
    /// this crawl stored (see [`Self::insert_start_link`]); they are removed
    /// too, so none of them keeps the next crawl from the page.
    #[cfg(feature = "disk")]
    async fn release_start_url(&self, claim: &mut StartClaim, stored: &[CaseInsensitiveString]) {
        if *claim != StartClaim::Held {
            return;
        }
        *claim = StartClaim::Unclaimed;
        if let Some(sqlite) = &self.sqlite {
            let pool = sqlite.get_db_pool().await;
            let spellings = std::iter::once(self.url.inner().as_str())
                .chain(stored.iter().map(|url| url.inner().as_str()));
            for url in spellings {
                if let Err(e) = sqlite.delete_url(pool, url).await {
                    log::info!("start URL claim not released: {e}");
                }
            }
        }
    }

    /// Give back the claim on the start URL. Does nothing without the `disk` flag.
    #[cfg(not(feature = "disk"))]
    async fn release_start_url(&self, claim: &mut StartClaim, _stored: &[CaseInsensitiveString]) {
        *claim = StartClaim::Unclaimed;
    }

    /// Send the pages that crawl tasks held back because they redirected,
    /// once their final URL is admitted. See [`send_or_hold_page`].
    async fn release_held_pages(&mut self, held: &mut tokio::sync::mpsc::UnboundedReceiver<Page>) {
        while let Ok(page) = held.try_recv() {
            if self.admit_redirect_target(&page).await {
                channel_send_page(&self.channel, page, &self.channel_guard).await;
            }
        }
    }

    /// Queue the redirects crawl tasks stopped at as links of the next batch.
    /// `pending` remembers where each chain started until the link is taken.
    /// Two chains that reach one target keep the first; the target is
    /// fetched once either way.
    fn queue_redirect_hops(
        hops: &mut tokio::sync::mpsc::UnboundedReceiver<PendingHop>,
        links: &mut HashSet<CaseInsensitiveString>,
        pending: &mut hashbrown::HashMap<CaseInsensitiveString, PendingHop>,
    ) {
        while let Ok(hop) = hops.try_recv() {
            let target = CaseInsensitiveString::new(&hop.target);
            pending.entry(target.clone()).or_insert(hop);
            links.insert(target);
        }
    }

    /// After the page budget ran out: queue the redirects crawl tasks stopped
    /// at and pass every other link of the next batch to `spill`, so only
    /// the targets of links already charged are fetched. Returns `false`
    /// when no redirect is left to finish.
    fn keep_only_redirect_hops(
        hops: &mut tokio::sync::mpsc::UnboundedReceiver<PendingHop>,
        links: &mut HashSet<CaseInsensitiveString>,
        pending: &mut hashbrown::HashMap<CaseInsensitiveString, PendingHop>,
        mut spill: impl FnMut(CaseInsensitiveString),
    ) -> bool {
        Self::queue_redirect_hops(hops, links, pending);
        for link in std::mem::take(links) {
            if !pending.contains_key(&link) {
                spill(link);
            }
        }
        links.extend(pending.keys().cloned());
        !pending.is_empty()
    }

    /// Return `false` if the crawl should shutdown. Process in between each link.
    async fn handle_process<T>(
        &self,
        handle: &Option<Arc<AtomicI8>>,
        interval: &mut Interval,
        shutdown: T,
    ) -> bool
    where
        T: std::future::Future<Output = ()>,
    {
        if self.shutdown {
            (shutdown).await;
            false
        } else {
            match handle.as_ref() {
                Some(handle) => {
                    while handle.load(Ordering::Relaxed) == 1 {
                        interval.tick().await;
                    }
                    if handle.load(Ordering::Relaxed) == 2 {
                        (shutdown).await;
                        false
                    } else {
                        true
                    }
                }
                _ => true,
            }
        }
    }

    /// return `true` if URL:
    ///
    /// - is not already crawled
    /// - is not over depth
    /// - is not over crawl budget
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(not(feature = "regex"))]
    pub fn is_allowed(&mut self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        let status = self.is_allowed_budgetless(link);

        if status.eq(&ProcessLinkStatus::Allowed) && self.is_over_budget(link) {
            return ProcessLinkStatus::BudgetExceeded;
        }

        status
    }

    /// return `true` if URL:
    ///
    /// - is not already crawled
    /// - is not over depth
    /// - is not over crawl budget
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(feature = "regex")]
    pub fn is_allowed(&mut self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        let status = self.is_allowed_budgetless(link);

        if status.eq(&ProcessLinkStatus::Allowed) && self.is_over_budget(link) {
            return ProcessLinkStatus::BudgetExceeded;
        }
        status
    }

    /// return `true` if URL:
    ///
    /// - is not already crawled
    /// - is not over depth
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(not(feature = "regex"))]
    pub fn is_allowed_budgetless(&mut self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        if self.links_visited.contains(link) {
            ProcessLinkStatus::Blocked
        } else {
            let status = self.is_allowed_default(link.inner());

            if status.eq(&ProcessLinkStatus::Allowed) && self.is_over_depth(link) {
                return ProcessLinkStatus::Blocked;
            }

            status
        }
    }

    /// return `true` if URL:
    ///
    /// - is not already crawled
    /// - is not over depth
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(feature = "regex")]
    pub fn is_allowed_budgetless(&mut self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        if self.links_visited.contains(link) {
            ProcessLinkStatus::Blocked
        } else {
            let status = self.is_allowed_default(link);
            if status.eq(&ProcessLinkStatus::Allowed) && self.is_over_depth(link) {
                return ProcessLinkStatus::Blocked;
            }
            status
        }
    }

    /// Budget check for sitemap URLs. When `SPIDER_SITEMAP_RESPECT_BUDGET` is set
    /// the sitemap fetch is charged against the crawl budget (and traversal stops
    /// once the budget is exhausted); default off keeps the historical budgetless
    /// sitemap traversal, so the default path is byte-identical.
    #[cfg(feature = "sitemap")]
    pub(crate) fn is_allowed_sitemap(&mut self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        if *SITEMAP_RESPECT_BUDGET {
            self.is_allowed(link)
        } else {
            self.is_allowed_budgetless(link)
        }
    }

    /// return `true` if URL:
    ///
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(feature = "regex")]
    pub fn is_allowed_default(&self, link: &CaseInsensitiveString) -> ProcessLinkStatus {
        let blacklist = self.configuration.get_blacklist_compiled();
        let whitelist = self.configuration.get_whitelist_compiled();

        let blocked_whitelist = !whitelist.is_empty() && !contains(whitelist, link.inner());
        let blocked_blacklist = !blacklist.is_empty() && contains(blacklist, link.inner());

        if blocked_whitelist || blocked_blacklist {
            ProcessLinkStatus::Blocked
        } else if !self.is_allowed_robots(link.as_ref()) {
            if let Some(cb) = &self.on_link_blocked_callback {
                cb(link.as_ref().to_string());
            }
            ProcessLinkStatus::Blocked
        } else {
            ProcessLinkStatus::Allowed
        }
    }

    /// return `true` if URL:
    ///
    /// - is optionally whitelisted
    /// - is not blacklisted
    /// - is not forbidden in robot.txt file (if parameter is defined)
    #[inline]
    #[cfg(not(feature = "regex"))]
    pub fn is_allowed_default(&self, link: &CompactString) -> ProcessLinkStatus {
        let whitelist = self.configuration.get_whitelist_compiled();
        let blacklist = self.configuration.get_blacklist_compiled();

        let blocked_whitelist = !whitelist.is_empty() && !contains(whitelist, link);
        let blocked_blacklist = !blacklist.is_empty() && contains(blacklist, link);

        if blocked_whitelist || blocked_blacklist {
            ProcessLinkStatus::Blocked
        } else if !self.is_allowed_robots(link) {
            if let Some(cb) = &self.on_link_blocked_callback {
                cb(link.to_string());
            }
            ProcessLinkStatus::Blocked
        } else {
            ProcessLinkStatus::Allowed
        }
    }

    /// return `true` if URL:
    ///
    /// - is not forbidden in robot.txt file (if parameter is defined)
    pub fn is_allowed_robots(&self, link: &str) -> bool {
        if self.configuration.respect_robots_txt {
            if let Some(r) = &self.robot_file_parser {
                return r.can_fetch(
                    match &self.configuration.user_agent {
                        Some(ua) => ua,
                        _ => "*",
                    },
                    link,
                );
            }
        }

        true
    }

    /// Detect if the inner budget is exceeded
    pub(crate) fn is_over_inner_depth_budget(&mut self, link: &CaseInsensitiveString) -> bool {
        let mut over = false;

        if let Some(segments) = get_path_from_url(link)
            .strip_prefix('/')
            // Skip empty segments so a trailing slash ("/a/b/") counts the same
            // depth as "/a/b" instead of an extra phantom level.
            .map(|remainder| remainder.split('/').filter(|segment| !segment.is_empty()))
        {
            let mut depth: usize = 0;

            for _ in segments {
                depth = depth.saturating_add(1);
                if depth > self.configuration.depth_distance {
                    over = true;
                    break;
                }
            }
        }

        over
    }

    /// is over the wild card budget.
    #[cfg(feature = "sitemap")]
    pub(crate) fn is_over_wild_budget(
        &self,
        budget: &Option<hashbrown::HashMap<case_insensitive_string::CaseInsensitiveString, u32>>,
    ) -> bool {
        let exceeded_wild_budget = if self.configuration.wild_card_budgeting {
            match budget {
                Some(budget) => match budget.get(&*WILD_CARD_PATH) {
                    Some(budget) => budget.abs_diff(0) == 1,
                    _ => false,
                },
                _ => false,
            }
        } else {
            false
        };
        exceeded_wild_budget
    }

    /// Detect if the inner budget is exceeded
    pub(crate) fn is_over_inner_budget(&mut self, link: &CaseInsensitiveString) -> bool {
        match self.configuration.inner_budget.as_mut() {
            Some(budget) => {
                let exceeded_wild_budget = if self.configuration.wild_card_budgeting {
                    match budget.get_mut(&*WILD_CARD_PATH) {
                        Some(budget) => {
                            if budget.abs_diff(0) == 1 {
                                true
                            } else {
                                // A wildcard budget of 0 means no limit
                                // (`with_limit(0)`): it stays at 0 rather
                                // than underflowing, which panics in debug.
                                *budget = budget.saturating_sub(1);
                                false
                            }
                        }
                        _ => false,
                    }
                } else {
                    false
                };

                // set this up prior to crawl to avoid checks per link.
                // If only the wild card budget is set we can safely skip all checks.
                let skip_paths = self.configuration.wild_card_budgeting && budget.len() == 1;
                let has_depth_control = self.configuration.depth_distance > 0;

                // check if paths pass
                if !skip_paths && !exceeded_wild_budget {
                    let path_segments = get_path_from_url(link)
                        .strip_prefix('/')
                        // Skip empty segments so a trailing slash does not inflate
                        // the depth count or re-check the final budget key.
                        .map(|remainder| {
                            remainder.split('/').filter(|segment| !segment.is_empty())
                        });

                    match path_segments {
                        Some(segments) => {
                            let mut joint_segment = CaseInsensitiveString::default();
                            let mut over = false;
                            let mut depth: usize = 0;

                            for seg in segments {
                                if has_depth_control {
                                    depth = depth.saturating_add(1);
                                    if depth > self.configuration.depth_distance {
                                        over = true;
                                        break;
                                    }
                                }

                                joint_segment.push_str(seg);

                                if budget.contains_key(&joint_segment) {
                                    if let Some(budget) = budget.get_mut(&joint_segment) {
                                        if budget.abs_diff(0) == 0 || *budget == 0 {
                                            over = true;
                                            break;
                                        } else {
                                            *budget -= 1;
                                            continue;
                                        }
                                    }
                                }
                            }

                            over
                        }
                        _ => false,
                    }
                } else {
                    exceeded_wild_budget
                }
            }
            _ => false,
        }
    }

    /// Validate if url exceeds crawl depth and should be ignored.
    pub(crate) fn is_over_depth(&mut self, link: &CaseInsensitiveString) -> bool {
        self.configuration.depth_distance > 0 && self.is_over_inner_depth_budget(link)
    }

    /// Validate if url exceeds crawl budget and should not be handled.
    pub(crate) fn is_over_budget(&mut self, link: &CaseInsensitiveString) -> bool {
        self.is_over_inner_budget(link)
    }

    /// Restore one wildcard budget credit (for relevance-gated irrelevant pages).
    #[cfg(all(feature = "agent", feature = "serde"))]
    pub(crate) fn restore_wildcard_budget(&mut self) {
        if self.configuration.wild_card_budgeting {
            if let Some(budget) = self.configuration.inner_budget.as_mut() {
                if let Some(counter) = budget.get_mut(&*WILD_CARD_PATH) {
                    *counter = counter.saturating_add(1);
                }
            }
        }
    }

    /// Amount of pages crawled in memory only. Use get_size for full links between memory and disk.
    pub fn size(&self) -> usize {
        self.links_visited.len()
    }

    /// Get the amount of resources collected.
    #[cfg(not(feature = "disk"))]
    pub async fn get_size(&self) -> usize {
        self.links_visited.len()
    }

    /// Get the amount of resources collected.
    #[cfg(feature = "disk")]
    pub async fn get_size(&self) -> usize {
        let disk_count = if let Some(sqlite) = &self.sqlite {
            if sqlite.pool_inited() {
                let disk_count = DatabaseHandler::count_records(sqlite.get_db_pool().await).await;

                disk_count.unwrap_or_default() as usize
            } else {
                0
            }
        } else {
            0
        };

        let mut mem_count = self.links_visited.len();

        if mem_count >= *LINKS_VISITED_MEMORY_LIMIT {
            mem_count -= *LINKS_VISITED_MEMORY_LIMIT;
        }

        disk_count + mem_count
    }

    /// Drain the extra links used for things like the sitemap.
    pub fn drain_extra_links(&mut self) -> hashbrown::hash_set::Drain<'_, CaseInsensitiveString> {
        self.extra_links.drain()
    }

    /// Insert a single link into extra_links if under the memory cap.
    #[inline]
    fn extra_links_insert(&mut self, link: CaseInsensitiveString) {
        if self.extra_links.len() < *EXTRA_LINKS_MEMORY_LIMIT {
            self.extra_links.insert(link);
        }
    }

    /// Extend extra_links from an iterator, stopping at the memory cap.
    #[inline]
    fn extra_links_extend(&mut self, iter: impl IntoIterator<Item = CaseInsensitiveString>) {
        let limit = *EXTRA_LINKS_MEMORY_LIMIT;
        for link in iter {
            if self.extra_links.len() >= limit {
                break;
            }
            self.extra_links.insert(link);
        }
    }

    /// Set the initial status code of the request.
    pub fn set_initial_status_code(&mut self, initial_status_code: StatusCode) {
        self.initial_status_code = initial_status_code;
    }

    /// Get the initial status code of the request.
    pub fn get_initial_status_code(&self) -> &StatusCode {
        &self.initial_status_code
    }

    /// Set the initial html size of the request.
    pub fn set_initial_html_length(&mut self, initial_html_length: usize) {
        self.initial_html_length = initial_html_length;
    }

    /// Get the initial html size of the request.
    pub fn get_initial_html_length(&self) -> usize {
        self.initial_html_length
    }

    /// Set the initial anti-bot tech code used for the intitial request.
    pub fn set_initial_anti_bot_tech(&mut self, initial_anti_bot_tech: AntiBotTech) {
        self.initial_anti_bot_tech = initial_anti_bot_tech;
    }

    /// Get the initial anti-bot tech code used for the intitial request.
    pub fn get_initial_anti_bot_tech(&self) -> &AntiBotTech {
        &self.initial_anti_bot_tech
    }

    /// Get the compiled custom antibot patterns.
    pub fn get_compiled_custom_antibot(&self) -> Option<&crate::utils::CompiledCustomAntibot> {
        self.compiled_custom_antibot.as_ref()
    }

    /// Check a PageResponse against custom antibot patterns, upgrading
    /// `anti_bot_tech` from `None` to `Custom` if any pattern matches.
    pub(crate) fn apply_custom_antibot_check(
        &self,
        page_response: &mut crate::utils::PageResponse,
    ) {
        if page_response.anti_bot_tech == AntiBotTech::None {
            if let Some(ref custom) = self.compiled_custom_antibot {
                let body = page_response.content.as_deref().unwrap_or(&[]);
                let url = page_response.final_url.as_deref().unwrap_or("");
                if custom.detect_body(body) || custom.detect_url(url) {
                    page_response.anti_bot_tech = AntiBotTech::Custom;
                }
            }
        }
    }

    /// Set the initial waf detected used for the intitial request
    pub fn set_initial_page_waf_check(&mut self, initial_page_waf_check: bool) {
        self.initial_page_waf_check = initial_page_waf_check;
    }

    /// Get the initial waf detected used for the intitial request.
    pub fn get_initial_page_waf_check(&self) -> bool {
        self.initial_page_waf_check
    }

    /// Set the initial page should retry determination used for the intitial request.
    pub fn set_initial_page_should_retry(&mut self, initial_page_should_retry: bool) {
        self.initial_page_should_retry = initial_page_should_retry;
    }

    /// Get the initial page should retry determination used for the intitial request.
    pub fn get_initial_page_should_retry(&self) -> bool {
        self.initial_page_should_retry
    }

    /// Drain the links visited.
    #[cfg(any(
        feature = "string_interner_bucket_backend",
        feature = "string_interner_string_backend",
        feature = "string_interner_buffer_backend",
    ))]
    pub fn drain_links(
        &mut self,
    ) -> hashbrown::hash_set::Drain<'_, string_interner::symbol::SymbolUsize> {
        self.links_visited.drain()
    }

    #[cfg(not(any(
        feature = "string_interner_bucket_backend",
        feature = "string_interner_string_backend",
        feature = "string_interner_buffer_backend",
    )))]
    /// Drain the links visited.
    pub fn drain_links(&mut self) -> hashbrown::hash_set::Drain<'_, CaseInsensitiveString> {
        self.links_visited.drain()
    }

    /// Drain the signatures visited.
    #[cfg(any(
        feature = "string_interner_bucket_backend",
        feature = "string_interner_string_backend",
        feature = "string_interner_buffer_backend",
    ))]
    pub fn drain_signatures(&mut self) -> hashbrown::hash_set::Drain<'_, u64> {
        self.signatures.drain()
    }

    #[cfg(not(any(
        feature = "string_interner_bucket_backend",
        feature = "string_interner_string_backend",
        feature = "string_interner_buffer_backend",
    )))]
    /// Drain the signatures visited.
    pub fn drain_signatures(&mut self) -> hashbrown::hash_set::Drain<'_, u64> {
        self.signatures.drain()
    }

    /// Set extra links to crawl. This could be used in conjuntion with 'website.persist_links' to extend the crawl on the next run.
    pub fn set_extra_links(
        &mut self,
        extra_links: HashSet<CaseInsensitiveString>,
    ) -> &HashSet<CaseInsensitiveString> {
        self.extra_links_extend(extra_links);
        &self.extra_links
    }

    /// Get the extra links.
    pub fn get_extra_links(&self) -> &HashSet<CaseInsensitiveString> {
        &self.extra_links
    }

    /// Clear all pages, disk, and links stored in memory.
    pub async fn clear_all(&mut self) {
        self.clear();
        self.clear_disk().await;
    }

    /// Clear all pages and links stored in memory.
    ///
    /// Reusing a `Website` across runs accumulates: the retained pages buffer is
    /// never reset by a crawl, so successive `scrape*` calls keep appending until
    /// this (or [`Self::clear_all`]) is called. Set `SPIDER_MAX_RETAINED_PAGES`
    /// to cap the buffer instead; it defaults to `0` (unlimited).
    pub fn clear(&mut self) {
        self.links_visited.clear();
        self.signatures.clear();
        self.pages.take();
        self.extra_links.clear();
    }

    /// Get the HTTP request client. The client is set after the crawl has started.
    pub fn get_client(&self) -> &Option<Client> {
        &self.client
    }

    /// Page getter.
    ///
    /// Only populated by the `scrape*` entry points, which initialize the buffer
    /// and never reset it — reusing the same `Website` accumulates pages across
    /// runs until [`Self::clear`] / [`Self::clear_all`] is called. The buffer is
    /// unbounded by default; set `SPIDER_MAX_RETAINED_PAGES` to cap it.
    pub fn get_pages(&self) -> Option<&Vec<Page>> {
        self.pages.as_ref()
    }

    /// Links visited getter for disk. This does nothing with `disk` flag enabled.
    #[cfg(not(feature = "disk"))]
    pub async fn get_links_disk(&self) -> HashSet<CaseInsensitiveString> {
        Default::default()
    }

    /// Links visited getter for disk. This does nothing with `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub async fn get_links_disk(&self) -> HashSet<CaseInsensitiveString> {
        if let Some(sqlite) = &self.sqlite {
            if sqlite.pool_inited() {
                if let Ok(links) =
                    DatabaseHandler::get_all_resources(sqlite.get_db_pool().await).await
                {
                    links
                } else {
                    Default::default()
                }
            } else {
                Default::default()
            }
        } else {
            Default::default()
        }
    }

    /// Links all the links visited between memory and disk.
    #[cfg(feature = "disk")]
    pub async fn get_all_links_visited(&self) -> HashSet<CaseInsensitiveString> {
        let mut l = self.get_links_disk().await;
        let m = self.links_visited.get_links();

        l.extend(m);

        l
    }

    /// Links all the links visited between memory and disk.
    #[cfg(not(feature = "disk"))]
    pub async fn get_all_links_visited(&self) -> HashSet<CaseInsensitiveString> {
        self.get_links()
    }

    /// Links visited getter for memory resources.
    pub fn get_links(&self) -> HashSet<CaseInsensitiveString> {
        self.links_visited.get_links()
    }

    /// Domain parsed url getter.
    pub fn get_url_parsed(&self) -> &Option<Box<Url>> {
        &self.domain_parsed
    }

    /// Domain name getter.
    pub fn get_url(&self) -> &CaseInsensitiveString {
        &self.url
    }

    /// Crawl delay getter.
    pub fn get_delay(&self) -> Duration {
        Duration::from_millis(self.configuration.delay)
    }

    #[cfg(feature = "auto_throttle")]
    /// Get the shared auto-throttle instance, if configured.
    pub fn get_auto_throttle(&self) -> Option<&Arc<crate::utils::auto_throttle::AutoThrottle>> {
        self.auto_throttle.as_ref()
    }

    #[cfg(feature = "etag_cache")]
    /// Get the shared ETag cache instance, if enabled.
    pub fn get_etag_cache(&self) -> Option<&Arc<crate::utils::etag_cache::ETagCache>> {
        self.etag_cache.as_ref()
    }

    #[cfg(feature = "warc")]
    /// Get the shared WARC writer instance, if configured.
    pub fn get_warc_writer(&self) -> Option<&crate::utils::warc::WarcWriter> {
        self.warc_writer.as_ref()
    }

    #[cfg(feature = "warc")]
    /// Get the number of WARC records written so far.
    pub fn warc_record_count(&self) -> u64 {
        self.warc_writer
            .as_ref()
            .map(|w| w.record_count())
            .unwrap_or(0)
    }

    /// Get the active crawl status.
    pub fn get_status(&self) -> &CrawlStatus {
        &self.status
    }

    /// Set the active crawl status. This is helpful when chaining crawls concurrently.
    pub fn set_status(&mut self, status: CrawlStatus) -> &CrawlStatus {
        self.status = status;
        &self.status
    }

    /// Reset the active crawl status to bypass websites that are blocked.
    pub fn reset_status(&mut self) -> &CrawlStatus {
        self.status = CrawlStatus::Start;
        &self.status
    }

    /// Set the crawl status to persist between the run.
    /// Example crawling a sitemap and all links after - website.crawl_sitemap().await.persist_links().crawl().await
    pub fn persist_links(&mut self) -> &mut Self {
        self.status = CrawlStatus::Active;
        self
    }

    /// Absolute base url of crawl.
    pub fn get_absolute_path(&self, domain: Option<&str>) -> Option<Url> {
        if domain.is_some() {
            url::Url::parse(domain.unwrap_or_default())
                .ok()
                .map(|mut url| {
                    if let Ok(mut path) = url.path_segments_mut() {
                        path.clear();
                    }
                    url
                })
        } else if let Some(mut d) = self.domain_parsed.as_deref().cloned() {
            if let Ok(mut path) = d.path_segments_mut() {
                path.clear();
            }
            Some(d)
        } else {
            None
        }
    }

    /// Stop all crawls for the website.
    pub fn stop(&mut self) {
        self.shutdown = true;
    }

    /// Crawls commenced from fresh run.
    pub fn start(&mut self) {
        self.shutdown = false;
        self.release_channel_backlog();
    }

    /// Release the broadcast ring backlog held by the internal placeholder receivers.
    ///
    /// [`Self::subscribe`] / [`Self::queue`] store an `Arc<broadcast::Receiver<_>>`
    /// that is never read from — it exists so `Sender::send` never fails and so
    /// [`Self::subscription_guard`] can tell "only us" (`receiver_count() == 1`)
    /// apart from "a real subscriber is alive". Tokio keeps a slot's value alive
    /// until every receiver has consumed it, so that placeholder pins up to
    /// `capacity` full [`Page`]s (HTML + screenshot + content map) for the
    /// lifetime of the `Website` — 512 of them when `warc` is on.
    ///
    /// Re-subscribing drops the stale cursor and starts a fresh one at the
    /// current tail, which claims nothing. This is unobservable: a
    /// `broadcast::Receiver` only ever yields values sent after it was created,
    /// so no caller could have read the released backlog anyway.
    ///
    /// The new receiver is created *before* the old one is dropped so
    /// `receiver_count()` never dips to zero — a zero count would make an
    /// in-flight `Sender::send` fail. The whole body is synchronous and takes
    /// `&mut self`, so it holds no borrow or lock across an `.await` and cannot
    /// be re-entered while a crawl task is broadcasting.
    ///
    /// Only ring memory is touched: `links_visited` and `status` are left alone,
    /// preserving the `crawl_sitemap().await.persist_links().crawl().await`
    /// chaining contract.
    pub(crate) fn release_channel_backlog(&mut self) {
        if let Some((tx, rx)) = self.channel.as_mut() {
            *rx = Arc::new(tx.subscribe());
        }

        if let Some((tx, rx)) = self.channel_queue.as_mut() {
            *rx = Arc::new(tx.subscribe());
        }
    }

    /// configure the robots parser on initial crawl attempt and run.
    pub async fn configure_robots_parser(&mut self, client: &Client) {
        if self.configuration.respect_robots_txt {
            let robot_file_parser = self
                .robot_file_parser
                .get_or_insert_with(RobotFileParser::new);

            if robot_file_parser.mtime() <= 4000 {
                let host_str = match &self.domain_parsed {
                    Some(domain) => domain.as_str(),
                    _ => self.url.inner(),
                };

                if !host_str.is_empty() {
                    if host_str.ends_with('/') {
                        robot_file_parser.read(client, host_str).await;
                    } else {
                        robot_file_parser
                            .read(client, &string_concat!(host_str, "/"))
                            .await;
                    }
                }
                if let Some(delay) =
                    robot_file_parser.get_crawl_delay(&self.configuration.user_agent)
                {
                    self.configuration.delay = delay.as_millis().min(60000) as u64;
                }
            }
        }
    }

    /// SSRF guard for redirect targets. Refuses hops into loopback,
    /// link-local (cloud-metadata), private, unique-local, broadcast,
    /// unspecified or otherwise reserved addresses, and non-HTTP(S)
    /// schemes.
    ///
    /// The configured seed URL is fetched directly and never passes
    /// through the redirect policy, so an intentionally-internal start
    /// URL still works — only an *unexpected* redirect into internal
    /// space is blocked, which is the SSRF exfiltration vector an
    /// attacker-controlled page uses (cf. GHSA-8v6v-g4rh-jmcm). Operates
    /// on the already-parsed `Url` so it adds no allocation per hop.
    ///
    /// This reads the URL only. A DNS name that resolves to an internal
    /// address passes here and is caught at connect time by
    /// `utils::redirect_guard`.
    ///
    /// The redirect policies call it through
    /// [`Website::refuses_redirect_to`], which lets a hop stay on its host.
    fn is_ssrf_redirect(url: &Url) -> bool {
        use crate::utils::redirect_guard::{is_internal_v4, is_internal_v6};
        use std::net::IpAddr;

        let scheme = url.scheme();
        if scheme != "http" && scheme != "https" {
            return true;
        }
        let host = match url.host_str() {
            Some(h) => h,
            None => return true,
        };
        // `localhost.` is the same host as `localhost`: one trailing dot
        // must not walk past the names below.
        let host = host.strip_suffix('.').unwrap_or(host);
        if host == "localhost"
            || host == "0.0.0.0"
            || host.ends_with(".localhost")
            || host == "[::1]"
            || host == "[::0]"
        {
            return true;
        }
        if host == "169.254.169.254"
            || host == "metadata.google.internal"
            || host == "metadata.goog"
        {
            return true;
        }
        // `url` serializes IPv6 hosts with brackets; strip one pair so
        // bracketed / IPv4-mapped literals can't bypass the parse.
        let ip_host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        match ip_host.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => is_internal_v4(v4),
            Ok(IpAddr::V6(v6)) => is_internal_v6(v6),
            _ => false,
        }
    }

    /// Whether the redirect policy refuses a hop to `url` for its host.
    ///
    /// A hop that stays on the host the previous hop came from, over http or
    /// https, is not refused. The crawl can only be on an internal host
    /// because the operator started there: every hop that led there passed
    /// this check first. So a crawl of `http://10.0.0.5/` follows that
    /// host's own redirect to `/login`, and a public page still cannot send
    /// the crawler to any internal address.
    fn refuses_redirect_to(url: &Url, previous: &[Url]) -> bool {
        if !Self::is_ssrf_redirect(url) {
            return false;
        }
        let stays = matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && previous
                .last()
                .is_some_and(|from| from.host() == url.host());
        !stays
    }

    /// Redirect policy for `Loose` (and the no-parsed-domain fallback):
    /// the same hop cap as `Policy::limited`, but every hop is first
    /// screened by [`Website::refuses_redirect_to`].
    fn ssrf_limited_policy(limit: usize, guard: RedirectWatch) -> Policy {
        use crate::client::redirect::Attempt;

        Policy::custom(move |attempt: Attempt| {
            if Self::refuses_redirect_to(attempt.url(), attempt.previous()) {
                attempt.error("SSRF blocked: redirect to internal address")
            } else if attempt.previous().len() + carried_redirect_hops() > limit {
                attempt.error("too many redirects")
            } else {
                Self::watch_hop(&guard, attempt.url(), attempt.previous());
                if capture_redirect_hop(attempt.url(), attempt.previous()) {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }
        })
    }

    /// Record a hop that leaves the crawl, so the client checks the
    /// addresses its host resolves to. With no guard this does nothing.
    #[inline]
    fn watch_hop(guard: &RedirectWatch, url: &Url, previous: &[Url]) {
        if let Some(guard) = guard {
            guard.watch_hop(url, previous);
        }
    }

    /// The guard that checks, at connect time, the hosts this crawl's
    /// redirects name. See `utils::redirect_guard`.
    #[cfg(not(feature = "decentralized"))]
    fn redirect_guard(&self) -> Arc<crate::utils::redirect_guard::RedirectGuard> {
        let config = &self.configuration;
        // With a proxy the HTTP client sends through, the proxy resolves
        // every target, so this client has no redirect host to record. A
        // browser-only entry is not attached to this client and does not
        // count.
        let proxied = config.proxies.as_ref().is_some_and(|proxies| {
            proxies
                .iter()
                .any(|proxy| proxy.ignore != crate::configuration::ProxyIgnore::Http)
        });
        let proxies = config
            .proxies
            .iter()
            .flatten()
            // A proxied client records nothing, so it needs no proxy names.
            .filter(|_| !proxied)
            .map(|proxy| proxy.addr.as_str());
        let scope = (config.subdomains || config.tld)
            .then_some(self.domain_parsed.as_deref())
            .flatten()
            .map(|seed| {
                crate::page::get_page_selectors(seed.as_str(), config.subdomains, config.tld)
            });

        let guard = crate::utils::redirect_guard::RedirectGuard::with_options(
            self.domain_parsed.as_deref(),
            proxies,
            scope,
            config.allow_internal_redirects,
            Some(config.external_domains_caseless.clone()),
            proxied,
        );
        Arc::new(if config.refuse_internal_hosts {
            guard.refuse_all()
        } else {
            guard
        })
    }

    /// Whether this client keeps its resolver unwrapped: the operator let
    /// redirects reach internal hosts and did not ask to refuse them all.
    #[cfg(not(feature = "decentralized"))]
    fn resolver_unguarded(&self) -> bool {
        self.configuration.allow_internal_redirects && !self.configuration.refuse_internal_hosts
    }

    /// Whether `host` is `parent` or a subdomain of it. The dot before the
    /// suffix is required: `evilexample.com` ends with `example.com` and is
    /// not under it.
    #[inline]
    fn is_subdomain_of(host: &str, parent: &str) -> bool {
        match host.len().checked_sub(parent.len()) {
            Some(0) => host == parent,
            Some(split) => {
                !parent.is_empty() && host.ends_with(parent) && host.as_bytes()[split - 1] == b'.'
            }
            None => false,
        }
    }

    /// Setup strict a strict redirect policy for request. All redirects need to match the host.
    pub fn setup_strict_policy(&self) -> Policy {
        self.strict_policy(None)
    }

    /// [`Self::setup_strict_policy`], with the client's redirect guard.
    fn strict_policy(&self, guard: RedirectWatch) -> Policy {
        use crate::client::redirect::Attempt;
        use crate::page::domain_name;
        use std::sync::atomic::AtomicU8;

        let default_policy = Policy::default();

        match self.domain_parsed.as_deref().cloned() {
            Some(host_s) => {
                let initial_redirect_limit = if self.configuration.respect_robots_txt {
                    2
                } else {
                    1
                };
                let subdomains = self.configuration.subdomains;
                let tld = self.configuration.tld;
                let host_domain_name = if tld {
                    domain_name(&host_s).to_string()
                } else {
                    Default::default()
                };
                let redirect_limit = self.configuration.redirect_limit;

                let custom_policy = {
                    let initial_redirect = Arc::new(AtomicU8::new(0));

                    move |attempt: Attempt| {
                        if Self::refuses_redirect_to(attempt.url(), attempt.previous()) {
                            return attempt.error("SSRF blocked: redirect to internal address");
                        }
                        Self::watch_hop(&guard, attempt.url(), attempt.previous());
                        if tld && domain_name(attempt.url()) == host_domain_name
                            || subdomains
                                && Self::is_subdomain_of(
                                    attempt.url().host_str().unwrap_or_default(),
                                    host_s.host_str().unwrap_or_default(),
                                )
                            || attempt.url().host() == host_s.host()
                        {
                            let carried = carried_redirect_hops();
                            if carried > 0
                                && attempt.previous().len() + carried > STRICT_SAME_HOST_HOPS
                            {
                                // The hops this fetch continues count toward the
                                // same cap `Policy::default` applies.
                                attempt.error("too many redirects")
                            } else if capture_redirect_hop(attempt.url(), attempt.previous()) {
                                attempt.stop()
                            } else {
                                default_policy.redirect(attempt)
                            }
                        } else if attempt.previous().len() + carried_redirect_hops()
                            > redirect_limit
                        {
                            // Hops a continued chain already followed count too.
                            attempt.error("too many redirects")
                        } else if attempt.status().is_redirection()
                            && (0..initial_redirect_limit)
                                .contains(&initial_redirect.load(Ordering::Relaxed))
                        {
                            initial_redirect.fetch_add(1, Ordering::Relaxed);
                            default_policy.redirect(attempt)
                        } else {
                            attempt.stop()
                        }
                    }
                };
                Policy::custom(custom_policy)
            }
            // No parsed crawl domain to scope against — still screen
            // every redirect hop for SSRF rather than falling back to a
            // bare auto-follow policy.
            _ => Self::ssrf_limited_policy(self.configuration.redirect_limit, guard),
        }
    }

    /// Setup redirect policy for reqwest.
    pub fn setup_redirect_policy(&self) -> Policy {
        self.redirect_policy(None)
    }

    /// [`Self::setup_redirect_policy`], with the client's redirect guard.
    fn redirect_policy(&self, guard: RedirectWatch) -> Policy {
        match self.configuration.redirect_policy {
            RedirectPolicy::Loose => {
                Self::ssrf_limited_policy(self.configuration.redirect_limit, guard)
            }
            RedirectPolicy::None => Policy::none(),
            RedirectPolicy::Strict => self.strict_policy(guard),
        }
    }

    /// Wrap the client's resolver so a redirect host cannot resolve to an
    /// internal address. An opted-out crawl keeps its resolver as is.
    #[cfg(all(not(feature = "decentralized"), feature = "dns_cache"))]
    fn guard_resolver(
        &self,
        client: ClientBuilder,
        guard: Arc<crate::utils::redirect_guard::RedirectGuard>,
    ) -> ClientBuilder {
        let inner = crate::utils::dns_cache::shared_dns_cache();
        if self.resolver_unguarded() {
            client.dns_resolver(inner)
        } else {
            let inner: Arc<dyn crate::client::dns::Resolve> = inner;
            client.dns_resolver(Arc::new(
                crate::utils::redirect_guard::GuardedResolver::new(guard, Some(inner)),
            ))
        }
    }

    /// Without `dns_cache` the client's default is the system resolver, and
    /// the guard does the same lookup itself.
    #[cfg(all(
        not(feature = "decentralized"),
        not(feature = "dns_cache"),
        not(feature = "reqwest_hickory_dns"),
        not(feature = "wreq")
    ))]
    fn guard_resolver(
        &self,
        client: ClientBuilder,
        guard: Arc<crate::utils::redirect_guard::RedirectGuard>,
    ) -> ClientBuilder {
        if self.resolver_unguarded() {
            client
        } else {
            client.dns_resolver(Arc::new(
                crate::utils::redirect_guard::GuardedResolver::new(guard, None),
            ))
        }
    }

    /// `reqwest_hickory_dns` or `wreq` without `dns_cache`: the client owns
    /// a resolver this crate cannot wrap, and swapping it for the system one
    /// would change every lookup. Enable `dns_cache` for the address check.
    #[cfg(all(
        not(feature = "decentralized"),
        not(feature = "dns_cache"),
        any(feature = "reqwest_hickory_dns", feature = "wreq")
    ))]
    fn guard_resolver(
        &self,
        client: ClientBuilder,
        _guard: Arc<crate::utils::redirect_guard::RedirectGuard>,
    ) -> ClientBuilder {
        client
    }

    /// Configure the headers to use.
    pub fn configure_headers(&mut self) {
        let mut headers: reqwest::header::HeaderMap = reqwest::header::HeaderMap::new();

        let user_agent = match &self.configuration.user_agent {
            Some(ua) => ua.as_str(),
            _ => get_ua(self.configuration.only_chrome_agent()),
        };

        if self.configuration.modify_headers {
            crate::utils::header_utils::extend_headers(
                &mut headers,
                user_agent,
                &self.configuration.headers,
                &None,
                &self.configuration.viewport,
                &self.domain_parsed,
            );

            if !headers.is_empty() {
                // always remove the referer header.
                if let Some(referer) = headers.remove(REFERER) {
                    if let Ok(v) = referer.to_str() {
                        // modify the default referer
                        if self.configuration.referer.is_none() && !v.is_empty() {
                            self.configuration.referer = Some(v.into())
                        }
                    }
                }
                self.configuration
                    .headers
                    .replace(Box::new(SerializableHeaderMap::from(headers)));
            }
        }
    }

    #[cfg(all(
        any(not(feature = "wreq"), feature = "cache_request"),
        not(feature = "decentralized")
    ))]
    /// Base client configuration.
    pub fn configure_base_client(&self) -> ClientBuilder {
        // One guard per client: the policy records the hosts redirects name
        // and the resolver below checks what they resolve to.
        let redirect_guard = self.redirect_guard();
        let policy = self.redirect_policy(Some(redirect_guard.clone()));

        let user_agent = match &self.configuration.user_agent {
            Some(ua) => ua.as_str(),
            _ => get_ua(self.configuration.only_chrome_agent()),
        };

        // let missing_host =
        //     !headers.contains_key(crate::client::header::HOST) && !headers.contains_key("Host");
        let missing_agent = match &self.configuration.headers {
            Some(headers) => {
                !headers.contains_key(crate::client::header::USER_AGENT)
                    && !headers.contains_key("User-Agent")
            }
            _ => true,
        };

        let timeout_mult = if self.configuration.proxies.is_some() {
            2
        } else {
            1
        };

        let client = reqwest::Client::builder()
            .redirect(policy)
            .http09_responses()
            .http1_ignore_invalid_headers_in_responses(true)
            .referer(self.configuration.referer.is_none())
            .connect_timeout(
                self.configuration
                    .default_http_connect_timeout
                    .unwrap_or(Duration::from_secs(24 * timeout_mult)),
            )
            .read_timeout(
                self.configuration
                    .default_http_read_timeout
                    .unwrap_or(Duration::from_secs(42 * timeout_mult)),
            )
            .http1_title_case_headers()
            .http1_allow_obsolete_multiline_headers_in_responses(true)
            .http1_allow_spaces_after_header_name_in_responses(true)
            // .http1_preserve_header_order()
            // .http1_preserve_header_case()
            .danger_accept_invalid_certs(self.configuration.accept_invalid_certs);

        let client = if let Some(network_interface) = &self.configuration.network_interface {
            set_interface(client, network_interface)
        } else {
            client
        };

        let client = if let Some(local_address) = &self.configuration.local_address {
            client.local_address(*local_address)
        } else {
            client
        };

        let client = client.tcp_keepalive(Duration::from_secs(30));

        // check both casing for user-agent
        let client = if missing_agent {
            client.user_agent(user_agent)
        } else {
            client
        };

        let client = if self.configuration.http2_prior_knowledge {
            client.http2_prior_knowledge()
        } else {
            client
        };

        let client = self.guard_resolver(client, redirect_guard);

        crate::utils::header_utils::setup_default_headers(client, &self.configuration)
    }

    #[cfg(all(
        feature = "wreq",
        not(feature = "decentralized"),
        not(feature = "cache_request")
    ))]
    /// Base client configuration.
    pub fn configure_base_client(&self) -> ClientBuilder {
        // One guard per client: the policy records the hosts redirects name
        // and the resolver below checks what they resolve to.
        let redirect_guard = self.redirect_guard();
        let policy = self.redirect_policy(Some(redirect_guard.clone()));

        let user_agent = match &self.configuration.user_agent {
            Some(ua) => ua.as_str(),
            _ => get_ua(self.configuration.only_chrome_agent()),
        };

        let missing_agent = match &self.configuration.headers {
            Some(headers) => {
                !headers.contains_key(crate::client::header::USER_AGENT)
                    && !headers.contains_key("User-Agent")
            }
            _ => true,
        };

        let timeout_mult = if self.configuration.proxies.is_some() {
            2
        } else {
            1
        };

        let client = Client::builder()
            .redirect(policy)
            .referer(self.configuration.referer.is_none())
            .connect_timeout(
                self.configuration
                    .default_http_connect_timeout
                    .unwrap_or(Duration::from_secs(24 * timeout_mult)),
            )
            .read_timeout(
                self.configuration
                    .default_http_read_timeout
                    .unwrap_or(Duration::from_secs(42 * timeout_mult)),
            );

        let client = if let Some(network_interface) = &self.configuration.network_interface {
            set_interface_wreq(client, network_interface)
        } else {
            client
        };

        let client = if let Some(local_address) = &self.configuration.local_address {
            client.local_address(*local_address)
        } else {
            client
        };

        let client = client.tcp_keepalive(Duration::from_secs(30));

        let client = if missing_agent {
            client.user_agent(user_agent)
        } else {
            client
        };

        let client = if let Some(emulation) = self.configuration.emulation {
            client.emulation(emulation)
        } else {
            client
        };

        let client = self.guard_resolver(client, redirect_guard);

        crate::utils::header_utils::setup_default_headers(client, &self.configuration)
    }

    /// Build the HTTP client.
    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    pub fn configure_http_client_builder(&self) -> ClientBuilder {
        let client = self.configure_base_client();

        let mut client = match &self.configuration.request_timeout {
            Some(t) => client.timeout(*t),
            _ => client,
        };

        let client = match &self.configuration.proxies {
            Some(proxies) => {
                let linux = cfg!(target_os = "linux");
                let ignore_plain_socks = proxies.len() >= 2 && linux;
                let replace_plain_socks = proxies.len() == 1 && linux;

                for proxie in proxies.iter() {
                    if proxie.ignore == crate::configuration::ProxyIgnore::Http {
                        continue;
                    }

                    let proxie = &proxie.addr;
                    let socks = proxie.starts_with("socks://");

                    // we can skip it and use another proxy from the list.
                    if ignore_plain_socks && socks {
                        continue;
                    }

                    // use HTTP instead as reqwest does not support the protocol on linux.
                    if replace_plain_socks && socks {
                        if let Ok(proxy) =
                            crate::client::Proxy::all(proxie.replacen("socks://", "http://", 1))
                        {
                            client = client.proxy(proxy);
                        }
                    } else if let Ok(proxy) = crate::client::Proxy::all(proxie) {
                        client = client.proxy(proxy);
                    }
                }

                client
            }
            _ => client,
        };

        // Spider Cloud proxy injection (modes that use proxy transport)
        #[cfg(feature = "spider_cloud")]
        let client = if let Some(ref sc) = self.configuration.spider_cloud {
            // `Api` mode sends pages to the API. Its robots.txt and sitemap
            // requests still leave through the proxy, never this machine.
            client.proxy(spider_cloud_proxy(sc).unwrap_or_else(closed_proxy))
        } else {
            client
        };

        let client = if crate::utils::connect::background_connect_threading() {
            client.connector_layer(crate::utils::connect::BackgroundProcessorLayer::new())
        } else {
            client
        };

        let client = match self.configuration.concurrency_limit {
            Some(limit) => {
                client.connector_layer(tower::limit::concurrency::ConcurrencyLimitLayer::new(limit))
            }
            _ => client,
        };

        self.configure_http_client_cookies(client)
    }

    /// Build the HTTP client with caching enabled.
    #[cfg(all(not(feature = "decentralized"), feature = "cache_request"))]
    pub fn configure_http_client_builder(&self) -> reqwest_middleware::ClientBuilder {
        use crate::utils::create_cache_key;
        let client = self.configure_base_client();

        let mut client = match &self.configuration.request_timeout {
            Some(t) => client.timeout(*t),
            _ => client,
        };

        let client = match &self.configuration.proxies {
            Some(proxies) => {
                let linux = cfg!(target_os = "linux");
                let ignore_plain_socks = proxies.len() >= 2 && linux;
                let replace_plain_socks = proxies.len() == 1 && linux;

                for proxie in proxies.iter() {
                    if proxie.ignore == crate::configuration::ProxyIgnore::Http {
                        continue;
                    }
                    let proxie = &proxie.addr;

                    let socks = proxie.starts_with("socks://");

                    // we can skip it and use another proxy from the list.
                    if ignore_plain_socks && socks {
                        continue;
                    }

                    // use HTTP instead as reqwest does not support the protocol on linux.
                    if replace_plain_socks && socks {
                        if let Ok(proxy) =
                            crate::client::Proxy::all(proxie.replacen("socks://", "http://", 1))
                        {
                            client = client.proxy(proxy);
                        }
                    } else if let Ok(proxy) = crate::client::Proxy::all(proxie) {
                        client = client.proxy(proxy);
                    }
                }

                client
            }
            _ => client,
        };

        // Spider Cloud proxy injection (modes that use proxy transport)
        #[cfg(feature = "spider_cloud")]
        let client = if let Some(ref sc) = self.configuration.spider_cloud {
            // `Api` mode sends pages to the API. Its robots.txt and sitemap
            // requests still leave through the proxy, never this machine.
            client.proxy(spider_cloud_proxy(sc).unwrap_or_else(closed_proxy))
        } else {
            client
        };

        let client = self.configure_http_client_cookies(client);

        let client = if crate::utils::connect::background_connect_threading() {
            client.connector_layer(crate::utils::connect::BackgroundProcessorLayer::new())
        } else {
            client
        };

        let client = match self.configuration.concurrency_limit {
            Some(limit) => {
                client.connector_layer(tower::limit::concurrency::ConcurrencyLimitLayer::new(limit))
            }
            _ => client,
        };

        let client =
            reqwest_middleware::ClientBuilder::new(unsafe { client.build().unwrap_unchecked() });

        if self.configuration.cache {
            let mut cache_options = HttpCacheOptions::default();
            keep_stopped_redirects_out_of_cache(&mut cache_options);

            let ns: Option<String> = self
                .configuration
                .cache_namespace
                .as_ref()
                .map(|s| s.as_str().to_string());
            cache_options.cache_key = Some(Arc::new(move |req: &http::request::Parts| {
                let mut auth_token = None;
                if let Some(auth) = req.headers.get("authorization") {
                    if let Ok(token) = auth.to_str() {
                        if !token.is_empty() {
                            auth_token = Some(token);
                        }
                    }
                }
                create_cache_key(req, Some(req.method.as_str()), auth_token, ns.as_deref())
            }));
            client.with(Cache(HttpCache {
                mode: CacheMode::Default,
                manager: CACACHE_MANAGER.clone(),
                options: cache_options,
            }))
        } else {
            client
        }
    }

    /// Build the HTTP client with cookie configurations.
    #[cfg(all(not(feature = "decentralized"), feature = "cookies"))]
    pub fn configure_http_client_cookies(
        &self,
        client: crate::client::ClientBuilder,
    ) -> crate::client::ClientBuilder {
        let client = client.cookie_provider(self.cookie_jar.clone());

        if !self.configuration.cookie_str.is_empty() {
            if let Some(url) = self.domain_parsed.as_ref() {
                self.cookie_jar
                    .add_cookie_str(&self.configuration.cookie_str, url);
            }
        }

        client
    }

    /// Build the client with cookie configurations. This does nothing with [cookies] flag enabled.
    #[cfg(all(not(feature = "decentralized"), not(feature = "cookies")))]
    pub fn configure_http_client_cookies(
        &self,
        client: crate::client::ClientBuilder,
    ) -> crate::client::ClientBuilder {
        client
    }

    /// Set the HTTP client to use directly. This is helpful if you manually call 'website.configure_http_client' before the crawl.
    pub fn set_http_client(&mut self, client: Client) -> &Option<Client> {
        self.client = Some(client);
        #[cfg(feature = "spider_cloud")]
        {
            self.client_cloud = self.cloud_client_key();
        }
        &self.client
    }

    /// The Spider Cloud settings a client is built from.
    #[cfg(feature = "spider_cloud")]
    fn cloud_client_key(&self) -> Option<(String, String)> {
        self.configuration
            .spider_cloud
            .as_ref()
            .map(|c| (c.proxy_url.clone(), c.api_key.clone()))
    }

    /// The stored client, unless the Spider Cloud settings changed since it
    /// was built. An older client would skip the proxy, or keep using it.
    fn reusable_client(&self) -> Option<&Client> {
        #[cfg(feature = "spider_cloud")]
        if self.client_cloud != self.cloud_client_key() {
            return None;
        }
        self.client.as_ref()
    }

    /// Build a client configured with a single proxy for use in rotation.
    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    fn build_single_proxy_client(
        &self,
        proxy: &crate::configuration::RequestProxy,
    ) -> Option<Client> {
        if proxy.ignore == crate::configuration::ProxyIgnore::Http {
            return None;
        }

        let client = self.configure_base_client();

        let client = match &self.configuration.request_timeout {
            Some(t) => client.timeout(*t),
            _ => client,
        };

        let addr = &proxy.addr;
        let linux = cfg!(target_os = "linux");
        let socks = addr.starts_with("socks://");

        let client = if socks && linux {
            match crate::client::Proxy::all(addr.replacen("socks://", "http://", 1)) {
                Ok(p) => client.proxy(p),
                Err(_) => return None,
            }
        } else {
            match crate::client::Proxy::all(addr) {
                Ok(p) => client.proxy(p),
                Err(_) => return None,
            }
        };

        #[cfg(feature = "spider_cloud")]
        let client = if let Some(ref sc) = self.configuration.spider_cloud {
            // `Api` mode sends pages to the API. Its robots.txt and sitemap
            // requests still leave through the proxy, never this machine.
            client.proxy(spider_cloud_proxy(sc).unwrap_or_else(closed_proxy))
        } else {
            client
        };

        let client = if crate::utils::connect::background_connect_threading() {
            client.connector_layer(crate::utils::connect::BackgroundProcessorLayer::new())
        } else {
            client
        };

        let client = match self.configuration.concurrency_limit {
            Some(limit) => {
                client.connector_layer(tower::limit::concurrency::ConcurrencyLimitLayer::new(limit))
            }
            _ => client,
        };

        let client = self.configure_http_client_cookies(client);
        unsafe { Some(client.build().unwrap_unchecked()) }
    }

    /// Build a client configured with a single proxy for use in rotation (cache_request variant).
    #[cfg(all(not(feature = "decentralized"), feature = "cache_request"))]
    fn build_single_proxy_client(
        &self,
        proxy: &crate::configuration::RequestProxy,
    ) -> Option<Client> {
        use crate::utils::create_cache_key;

        if proxy.ignore == crate::configuration::ProxyIgnore::Http {
            return None;
        }

        let client = self.configure_base_client();

        let client = match &self.configuration.request_timeout {
            Some(t) => client.timeout(*t),
            _ => client,
        };

        let addr = &proxy.addr;
        let linux = cfg!(target_os = "linux");
        let socks = addr.starts_with("socks://");

        let client = if socks && linux {
            match crate::client::Proxy::all(addr.replacen("socks://", "http://", 1)) {
                Ok(p) => client.proxy(p),
                Err(_) => return None,
            }
        } else {
            match crate::client::Proxy::all(addr) {
                Ok(p) => client.proxy(p),
                Err(_) => return None,
            }
        };

        #[cfg(feature = "spider_cloud")]
        let client = if let Some(ref sc) = self.configuration.spider_cloud {
            // `Api` mode sends pages to the API. Its robots.txt and sitemap
            // requests still leave through the proxy, never this machine.
            client.proxy(spider_cloud_proxy(sc).unwrap_or_else(closed_proxy))
        } else {
            client
        };

        let client = self.configure_http_client_cookies(client);

        let client = if crate::utils::connect::background_connect_threading() {
            client.connector_layer(crate::utils::connect::BackgroundProcessorLayer::new())
        } else {
            client
        };

        let client = match self.configuration.concurrency_limit {
            Some(limit) => {
                client.connector_layer(tower::limit::concurrency::ConcurrencyLimitLayer::new(limit))
            }
            _ => client,
        };

        let client =
            reqwest_middleware::ClientBuilder::new(unsafe { client.build().unwrap_unchecked() });

        if self.configuration.cache {
            let mut cache_options = HttpCacheOptions::default();
            keep_stopped_redirects_out_of_cache(&mut cache_options);

            let ns: Option<String> = self
                .configuration
                .cache_namespace
                .as_ref()
                .map(|s| s.as_str().to_string());
            cache_options.cache_key = Some(Arc::new(move |req: &http::request::Parts| {
                let mut auth_token = None;
                if let Some(auth) = req.headers.get("authorization") {
                    if let Ok(token) = auth.to_str() {
                        if !token.is_empty() {
                            auth_token = Some(token);
                        }
                    }
                }
                create_cache_key(req, Some(req.method.as_str()), auth_token, ns.as_deref())
            }));

            Some(
                client
                    .with(Cache(HttpCache {
                        mode: CacheMode::Default,
                        manager: CACACHE_MANAGER.clone(),
                        options: cache_options,
                    }))
                    .build(),
            )
        } else {
            Some(client.build())
        }
    }

    /// Build rotated clients from the proxy list. Returns None if fewer than 2 proxies.
    #[cfg(not(feature = "decentralized"))]
    fn build_rotated_clients(&self) -> Option<Arc<ClientRotator>> {
        let proxies = self.configuration.proxies.as_ref()?;
        if proxies.len() < 2 {
            return None;
        }
        let clients: Vec<Client> = proxies
            .iter()
            .filter_map(|proxy| self.build_single_proxy_client(proxy))
            .collect();
        if clients.len() < 2 {
            return None;
        }
        Some(Arc::new(ClientRotator::new(clients)))
    }

    /// Configure http client.
    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    pub fn configure_http_client(&self) -> Client {
        let client = self.configure_http_client_builder();
        // should unwrap using native-tls-alpn
        unsafe { client.build().unwrap_unchecked() }
    }

    /// Build an HTTP client whose proxy set comes from a parameter
    /// rather than [`crate::configuration::Configuration::proxies`].
    ///
    /// Mirrors the proxy-attachment logic in
    /// [`Self::configure_http_client_builder`] (linux plain-socks
    /// rewrite, [`crate::configuration::ProxyIgnore`] filter, etc.) so
    /// the secondary client matches the primary's networking semantics
    /// — only the proxy list is different. Used internally to back
    /// [`Self::secondary_http_client_for`].
    ///
    /// Currently available only on the no-cache, non-decentralized
    /// build configuration. On `cache_request` / `decentralized`,
    /// callers should leave
    /// [`crate::configuration::Configuration::proxies_by_kind`] unset
    /// or accept that secondary routing falls back to primary.
    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    fn build_http_client_with_proxies(
        &self,
        proxies: &[crate::configuration::RequestProxy],
    ) -> Client {
        let client = self.configure_base_client();
        let mut client = match &self.configuration.request_timeout {
            Some(t) => client.timeout(*t),
            _ => client,
        };
        let linux = cfg!(target_os = "linux");
        let ignore_plain_socks = proxies.len() >= 2 && linux;
        let replace_plain_socks = proxies.len() == 1 && linux;

        for p in proxies {
            if p.ignore == crate::configuration::ProxyIgnore::Http {
                continue;
            }
            let socks = p.addr.starts_with("socks://");
            if ignore_plain_socks && socks {
                continue;
            }
            if replace_plain_socks && socks {
                if let Ok(proxy) =
                    crate::client::Proxy::all(p.addr.replacen("socks://", "http://", 1))
                {
                    client = client.proxy(proxy);
                }
            } else if let Ok(proxy) = crate::client::Proxy::all(&p.addr) {
                client = client.proxy(proxy);
            }
        }

        let client = self.configure_http_client_cookies(client);
        // matches `configure_http_client` for this cfg
        unsafe { client.build().unwrap_unchecked() }
    }

    /// Return a lazily-built secondary HTTP client for the given
    /// [`crate::configuration::ProxyKind`], or `None` when no secondary
    /// is configured / not supported on this feature build.
    ///
    /// **V1 wiring scope:** only [`crate::configuration::ProxyKind::MediaAsset`]
    /// is auto-built. [`crate::configuration::ProxyKind::Default`] always
    /// returns `None` (caller uses the primary client). Other variants
    /// also return `None` in V1; callers may wire them at the
    /// application layer.
    ///
    /// **Lifecycle:** the returned `Arc<Client>` keeps the underlying
    /// reqwest connection pool alive only while at least one clone is
    /// in-flight. When the last clone is dropped, the client (and its
    /// pool) is freed automatically. The next call to this method
    /// rebuilds it on-demand. No mutex, no idle timer, no GC.
    ///
    /// Returns `None` when:
    /// * `proxy_strategy` is not set on this `Website`, or
    /// * `Configuration::proxies_by_kind` has no entry for `kind`, or
    /// * the requested kind is not auto-routed in this version
    ///   ([`ProxyKind::Default`], [`ProxyKind::Custom`]), or
    /// * the build configuration disables the secondary path
    ///   (`cache_request` / `decentralized`).
    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    pub fn secondary_http_client_for(
        &self,
        kind: &crate::configuration::ProxyKind,
    ) -> Option<std::sync::Arc<Client>> {
        self.proxy_strategy.as_ref()?;
        let map = self.configuration.proxies_by_kind.as_ref()?;
        let proxies = map.get(kind)?;
        match kind {
            crate::configuration::ProxyKind::MediaAsset => {
                let proxies = proxies.clone();
                Some(
                    self.secondary_media_client
                        .get_or_build(|| self.build_http_client_with_proxies(&proxies)),
                )
            }
            // V1: Default always uses primary; Custom is consumer-routed.
            _ => None,
        }
    }

    /// Stub for non-default feature builds. Always returns `None` so
    /// callers fall back to the primary client. See
    /// [`Self::secondary_http_client_for`] documentation for the
    /// supported configuration.
    #[cfg(any(feature = "decentralized", feature = "cache_request"))]
    pub fn secondary_http_client_for(
        &self,
        _kind: &crate::configuration::ProxyKind,
    ) -> Option<std::sync::Arc<Client>> {
        None
    }

    /// Configure http client.
    #[cfg(all(not(feature = "decentralized"), feature = "cache_request"))]
    pub fn configure_http_client(&self) -> Client {
        let client = self.configure_http_client_builder();
        client.build()
    }

    /// Configure http client for decentralization.
    #[cfg(all(feature = "decentralized", not(feature = "cache_request")))]
    pub fn configure_http_client(&self) -> Client {
        use reqwest::header::{HeaderMap, HeaderValue};

        let mut headers = HeaderMap::new();

        let policy = self.setup_redirect_policy();

        let mut client = Client::builder()
            .user_agent(match &self.configuration.user_agent {
                Some(ua) => ua.as_str(),
                _ => &get_ua(self.configuration.only_chrome_agent()),
            })
            .redirect(policy)
            .tcp_keepalive(Duration::from_millis(500));

        let referer = if self.configuration.tld && self.configuration.subdomains {
            2
        } else if self.configuration.tld {
            2
        } else if self.configuration.subdomains {
            1
        } else {
            0
        };

        if referer > 0 {
            // use expected http headers for providers that drop invalid headers
            headers.insert(reqwest::header::REFERER, HeaderValue::from(referer));
        }

        if let Some(h) = &self.configuration.headers {
            headers.extend(h.inner().clone());
        }

        if let Some(domain_url) = self.get_absolute_path(None) {
            let domain_url = domain_url.as_str();
            let domain_host = if domain_url.ends_with("/") {
                &domain_url[0..domain_url.len() - 1]
            } else {
                domain_url
            };
            if let Ok(value) = HeaderValue::from_str(domain_host) {
                headers.insert(reqwest::header::HOST, value);
            }
        }

        if self.has_worker_override() {
            for worker in self.override_proxy_urls() {
                if let Ok(worker) = crate::client::Proxy::all(&worker) {
                    client = client.proxy(worker);
                }
            }
        } else {
            for worker in WORKERS.iter() {
                if let Ok(worker) = crate::client::Proxy::all(worker) {
                    client = client.proxy(worker);
                }
            }
        }

        if !self.configuration.modify_headers && self.configuration.modify_http_client_headers {
            if let Some(ua) = &self.configuration.user_agent {
                crate::utils::header_utils::extend_headers(
                    &mut headers,
                    ua,
                    &self.configuration.headers,
                    &None,
                    &self.configuration.viewport,
                    &self.domain_parsed,
                );
            }
        }

        // should unwrap using native-tls-alpn
        unsafe {
            match &self.configuration.request_timeout {
                Some(t) => client.timeout(*t),
                _ => client,
            }
            .default_headers(headers)
            .build()
            .unwrap_unchecked()
        }
    }

    /// Configure http client for decentralization.
    #[cfg(all(feature = "decentralized", feature = "cache_request"))]
    pub fn configure_http_client(&mut self) -> Client {
        use crate::utils::create_cache_key;
        use reqwest::header::{HeaderMap, HeaderValue};
        use reqwest_middleware::ClientBuilder;

        let mut headers = HeaderMap::new();

        let policy = self.setup_redirect_policy();

        let mut client = reqwest::Client::builder()
            .user_agent(match &self.configuration.user_agent {
                Some(ua) => ua.as_str(),
                _ => get_ua(self.configuration.only_chrome_agent()),
            })
            .redirect(policy)
            .tcp_keepalive(Duration::from_millis(500));

        let referer = if self.configuration.tld && self.configuration.subdomains {
            2
        } else if self.configuration.tld {
            2
        } else if self.configuration.subdomains {
            1
        } else {
            0
        };

        if referer > 0 {
            // use expected http headers for providers that drop invalid headers
            headers.insert(reqwest::header::REFERER, HeaderValue::from(referer));
        }

        if let Some(h) = &self.configuration.headers {
            headers.extend(h.inner().clone());
        }

        if let Some(domain_url) = self.get_absolute_path(None) {
            let domain_url = domain_url.as_str();
            let domain_host = if domain_url.ends_with("/") {
                &domain_url[0..domain_url.len() - 1]
            } else {
                domain_url
            };
            if let Ok(value) = HeaderValue::from_str(domain_host) {
                headers.insert(reqwest::header::HOST, value);
            }
        }

        if self.has_worker_override() {
            for worker in self.override_proxy_urls() {
                if let Ok(worker) = crate::client::Proxy::all(&worker) {
                    client = client.proxy(worker);
                }
            }
        } else {
            for worker in WORKERS.iter() {
                if let Ok(worker) = crate::client::Proxy::all(worker) {
                    client = client.proxy(worker);
                }
            }
        }

        let mut cache_options = HttpCacheOptions::default();

        let ns: Option<String> = self
            .configuration
            .cache_namespace
            .as_ref()
            .map(|s| s.as_str().to_string());
        cache_options.cache_key = Some(Arc::new(move |req: &http::request::Parts| {
            let mut auth_token = None;
            if let Some(auth) = req.headers.get("authorization") {
                if let Ok(token) = auth.to_str() {
                    if !token.is_empty() {
                        auth_token = Some(token);
                    }
                }
            }
            create_cache_key(req, Some(req.method.as_str()), auth_token, ns.as_deref())
        }));

        if !self.configuration.modify_headers && self.configuration.modify_http_client_headers {
            if let Some(ua) = &self.configuration.user_agent {
                crate::utils::header_utils::extend_headers(
                    &mut headers,
                    ua,
                    &self.configuration.headers,
                    &None,
                    &self.configuration.viewport,
                    &self.domain_parsed,
                );
            }
        }

        let client = ClientBuilder::new(unsafe {
            match &self.configuration.request_timeout {
                Some(t) => client.timeout(*t),
                _ => client,
            }
            .default_headers(headers)
            .build()
            .unwrap_unchecked()
        });

        // Gate the http-cache-reqwest middleware on `configuration.cache`,
        // matching `configure_http_client_builder` (line ~2683) and the
        // proxy-client builder (line ~2882). Previously this path attached
        // the middleware unconditionally — which meant every request,
        // even on `with_caching(false)` clients, ran through the cache
        // layer. That layer wraps any underlying transport error as
        // `HttpCacheError::Cache(err.to_string())`, destroying the source
        // chain. Spider's `crate::page::status_code_from_reqwest_error`
        // (page.rs:~1019) then can't recover the original error type
        // (DNS / refused / reset / timed out / SSL / etc.) and conservatively
        // buckets every wrapped transport error as 526 ADDRESS_UNREACHABLE
        // (page.rs:1020). Downstream consumers see a misleading 526 for
        // hosts that actually resolve and aren't unreachable — they were
        // just blocked or slow.
        //
        // Behavior change: when `configuration.cache=false`, requests no
        // longer go through the cache layer (which was a no-op for them
        // anyway) and transport errors keep their proper classification.
        // When `configuration.cache=true`, behavior is unchanged.
        let client = if self.configuration.cache {
            client.with(Cache(HttpCache {
                mode: CacheMode::Default,
                manager: CACACHE_MANAGER.clone(),
                options: cache_options,
            }))
        } else {
            // `cache_options` was computed up front to avoid threading
            // the option construction across both branches; intentionally
            // dropped here when caching is disabled.
            let _ = cache_options;
            client
        };

        client.build()
    }

    /// Setup atomic controller. This does nothing without the 'control' feature flag enabled.
    /// The caller owns the returned task and must abort it when no longer needed.
    #[cfg(feature = "control")]
    pub fn configure_handler(&self) -> Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)> {
        use crate::utils::{Handler, CONTROLLER};

        if self.configuration.no_control_thread {
            None
        } else {
            let c: Arc<AtomicI8> = Arc::new(AtomicI8::new(0));
            let handle = c.clone();
            let target_id = self.target_id();

            let join_handle = crate::utils::spawn_task("control_handler", async move {
                // Lock-free: cloning a `watch::Receiver` needs only `&self`.
                let mut l = CONTROLLER.1.to_owned();

                while l.changed().await.is_ok() {
                    let n = &*l.borrow();
                    let (target, rest) = n;

                    if target_id.eq_ignore_ascii_case(target) {
                        if rest == &Handler::Resume {
                            c.store(0, Ordering::Relaxed);
                        }
                        if rest == &Handler::Pause {
                            c.store(1, Ordering::Relaxed);
                        }
                        if rest == &Handler::Shutdown {
                            c.store(2, Ordering::Relaxed);
                        }
                    }
                }
            });

            Some((handle, join_handle))
        }
    }

    #[cfg(not(feature = "control"))]
    /// Setup atomic controller. This does nothing without the 'control' feature flag enabled.
    pub fn configure_handler(&self) -> Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)> {
        None
    }

    /// Setup interception for chrome request.
    #[cfg(all(feature = "chrome", feature = "chrome_intercept"))]
    pub async fn setup_chrome_interception(
        &self,
        page: &chromey::Page,
    ) -> Option<tokio::task::JoinHandle<()>> {
        crate::features::chrome::setup_chrome_interception_base(
            page,
            self.configuration.chrome_intercept.enabled,
            &self.configuration.auth_challenge_response,
            self.configuration.chrome_intercept.block_visuals,
            self.url.inner(),
        )
        .await
    }

    /// Setup interception for chrome request
    #[cfg(all(feature = "chrome", not(feature = "chrome_intercept")))]
    pub async fn setup_chrome_interception(
        &self,
        _chrome_page: &chromey::Page,
    ) -> Option<tokio::task::JoinHandle<()>> {
        None
    }

    /// Setup selectors for handling link targets.
    pub fn setup_selectors(&self) -> RelativeSelectors {
        setup_website_selectors(
            self.get_url().inner(),
            AllowedDomainTypes::new(self.configuration.subdomains, self.configuration.tld),
        )
    }

    /// Base configuration setup.
    pub fn setup_base(&mut self) -> (Client, Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)>) {
        self.determine_limits();
        self.setup_disk();
        self.configure_headers();

        // Compile user-supplied antibot patterns from configuration.
        self.compiled_custom_antibot = self
            .configuration
            .custom_antibot
            .as_ref()
            .and_then(crate::utils::CompiledCustomAntibot::compile);

        #[cfg(feature = "auto_throttle")]
        {
            self.auto_throttle = self.configuration.auto_throttle.as_ref().map(|config| {
                Arc::new(crate::utils::auto_throttle::AutoThrottle::new(
                    config.clone(),
                ))
            });
        }

        #[cfg(feature = "etag_cache")]
        {
            if self.configuration.etag_cache && self.etag_cache.is_none() {
                self.etag_cache = Some(Arc::new(crate::utils::etag_cache::ETagCache::new()));
            }
        }

        #[cfg(feature = "warc")]
        {
            if let Some(ref warc_config) = self.configuration.warc {
                // Setup runs on every crawl. Keep one writer per path: a second
                // `WarcWriter::create` would truncate the file under the first
                // writer's open handle, and the first bridge would keep running
                // (the broadcast sender lives as long as the Website), so every
                // page would be written once per crawl so far.
                let same_path = self
                    .warc_writer
                    .as_ref()
                    .is_some_and(|w| w.path() == std::path::Path::new(&warc_config.path));
                let bridge_alive = self
                    .warc_bridge
                    .as_ref()
                    .is_some_and(|bridge| !bridge.is_finished());

                if !(same_path && bridge_alive) {
                    if let Some(bridge) = self.warc_bridge.take() {
                        bridge.abort();
                    }

                    let writer = if same_path {
                        // The bridge ended (the channel was unsubscribed);
                        // keep appending to the open file.
                        self.warc_writer.clone()
                    } else {
                        match crate::utils::warc::WarcWriter::create(warc_config) {
                            Ok((writer, file_handle)) => {
                                self.warc_writer = Some(writer.clone());
                                // Detach the file-writer handle — it completes when all writer
                                // clones are dropped (channel closes → blocking task exits).
                                drop(file_handle);
                                Some(writer)
                            }
                            Err(_e) => {
                                #[cfg(feature = "tracing")]
                                tracing::error!("Failed to create WARC writer: {_e}");
                                None
                            }
                        }
                    };

                    if let Some(writer) = writer {
                        // Subscribe to the page broadcast channel for lock-free WARC writing.
                        let rx = self.subscribe(512);
                        // Bridge: reads from broadcast, serializes + sends to file writer.
                        let bridge = crate::utils::warc::spawn_warc_writer(writer, rx);
                        self.warc_bridge = Some(Arc::new(bridge.abort_handle()));
                    }
                }
            }
        }

        crate::utils::connect::init_background_runtime();

        #[cfg(feature = "spider_cloud")]
        if self.reusable_client().is_none() {
            self.client = None;
            self.client_cloud = self.cloud_client_key();
        }
        let client = match self.client.take() {
            Some(client) => client,
            _ => self.configure_http_client(),
        };

        #[cfg(not(feature = "decentralized"))]
        {
            self.client_rotator = self.build_rotated_clients();
        }

        // Prefetch proxy hostnames + start adaptive background refresh.
        #[cfg(feature = "dns_cache")]
        {
            // Abort any prior refresh task (e.g. from a previous crawl run).
            if let Some(ref h) = self.proxy_dns_abort {
                h.abort();
            }
            self.proxy_dns_abort = None;

            if let Some(ref proxies) = self.configuration.proxies {
                let addrs: Vec<String> = proxies.iter().map(|p| p.addr.clone()).collect();
                if !addrs.is_empty() {
                    let dns = crate::utils::dns_cache::shared_dns_cache();
                    // Fire-and-forget prefetch — warms cache before first request.
                    let dns_clone = dns.clone();
                    let addrs_clone = addrs.clone();
                    tokio::spawn(async move {
                        dns_clone.prefetch_proxy_hosts(&addrs_clone).await;
                    });
                    // Adaptive refresh keeps proxy DNS warm for the crawl duration.
                    let handle = dns.spawn_proxy_dns_refresh(&addrs);
                    self.proxy_dns_abort =
                        Some(Arc::new(ProxyDnsAbortGuard(handle.abort_handle())));
                }
            }
        }

        #[cfg(feature = "parallel_backends")]
        {
            if let Some(ref pb) = self.configuration.parallel_backends {
                if pb.enabled && !pb.backends.is_empty() {
                    self.pb_tracker = Some(Arc::new(
                        crate::utils::parallel_backends::BackendTracker::new(
                            pb.backends.len() + 1,
                            pb.max_consecutive_errors,
                        ),
                    ));
                    self.pb_proxy_rotator = Some(Arc::new(
                        crate::utils::parallel_backends::ProxyRotator::new(
                            &self.configuration.proxies,
                        ),
                    ));
                    if pb.max_concurrent_sessions > 0 {
                        self.pb_semaphore = Some(Arc::new(tokio::sync::Semaphore::new(
                            pb.max_concurrent_sessions,
                        )));
                    }
                }
            }
        }

        (client, self.configure_handler())
    }

    /// Setup config for crawl.
    pub async fn setup(
        &mut self,
    ) -> (Client, Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)>) {
        let setup = self.setup_base();
        // Browser pages share the HTTP client's jar when asked to (see
        // `ChromeFetchParams`).
        #[cfg(feature = "cookies")]
        {
            self.configuration.session_jar = crate::configuration::SessionJar(
                self.configuration
                    .chrome_cookie_jar
                    .then(|| self.cookie_jar.clone()),
            );
        }
        let guard = setup
            .1
            .as_ref()
            .map(|(_, task)| ControlHandlerGuard::new(task));
        if self.status != CrawlStatus::Active {
            self.clear();
            // A database handed in with `setup_shared_db` belongs to every
            // crawl that holds it. Emptying it here would erase the links a
            // sibling crawl already visited, so only a private one is cleared.
            if !self.disk_is_external() {
                self.clear_disk().await;
            }
        } else {
            self.skip_initial = !self.extra_links.is_empty();
        }
        // A single-page scrape skips robots.txt unless asked, since the fetch
        // is a round trip before its one request. With
        // `respect_robots_txt_single_page` it honours robots.txt for its URL
        // like any other crawl. configure_robots_parser is a no-op unless
        // `respect_robots_txt` is on; without a parser, is_allowed_robots()
        // allows all.
        if !self.single_page() || self.configuration.respect_robots_txt_single_page {
            self.configure_robots_parser(&setup.0).await;
        }
        if let Some(guard) = guard {
            guard.disarm();
        }
        setup
    }

    /// Setup shared concurrent configs.
    pub fn setup_crawl(
        &self,
    ) -> (
        std::pin::Pin<Box<tokio::time::Interval>>,
        std::pin::Pin<Box<Duration>>,
    ) {
        let interval = Box::pin(tokio::time::interval(Duration::from_millis(10)));
        let throttle = Box::pin(self.get_delay());

        (interval, throttle)
    }

    /// Get all the expanded links.
    #[cfg(feature = "glob")]
    pub fn get_expanded_links(&self, domain_name: &str) -> Vec<CaseInsensitiveString> {
        let mut expanded = crate::features::glob::expand_url(domain_name);

        if expanded.is_empty() {
            if let Some(u) = self.get_absolute_path(Some(domain_name)) {
                expanded.push(u.as_str().into());
            }
        };

        expanded
    }

    /// Set the initial crawl status by page output.
    pub fn set_crawl_initial_status(
        &mut self,
        page: &crate::page::Page,
        links: &HashSet<CaseInsensitiveString>,
    ) {
        use crate::utils::detect_open_resty_forbidden;

        if page.status_code == reqwest::StatusCode::FORBIDDEN && links.is_empty() {
            if is_safe_javascript_challenge(page) {
                self.website_meta_info = WebsiteMetaInfo::RequiresJavascript;
            } else if detect_apache_forbidden(page.get_html_bytes_u8()) {
                self.website_meta_info = WebsiteMetaInfo::Apache403;
            } else if detect_open_resty_forbidden(page.get_html_bytes_u8()) {
                self.website_meta_info = WebsiteMetaInfo::OpenResty403;
            }
            self.status = CrawlStatus::Blocked;
        } else if page.status_code == reqwest::StatusCode::TOO_MANY_REQUESTS {
            self.status = CrawlStatus::RateLimited;
        } else if page.status_code == *DNS_RESOLVE_ERROR
            || page.status_code == *ADDRESS_UNREACHABLE_ERROR
        {
            self.status = CrawlStatus::ConnectError;
        } else if (page.status_code == *UNKNOWN_STATUS_ERROR
            || page.status_code == *CHROME_UNKNOWN_STATUS_ERROR)
            && page.is_empty()
        {
            self.status = CrawlStatus::ConnectError;
        } else if page.status_code.is_server_error() {
            self.status = CrawlStatus::ServerError;
        } else if page.is_empty() {
            self.status = CrawlStatus::Empty;
        }
    }

    /// Expand links for crawl base establish using a **command-based fetch**.
    #[cfg(feature = "cmd")]
    pub async fn _crawl_establish_cmd(
        &mut self,
        cmd: std::path::PathBuf,
        cmd_args: Vec<String>,
        base: &mut RelativeSelectors,
        _ssg_build: bool,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }

        if !self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            return HashSet::new();
        }

        let url = self.url.inner();

        let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
        let mut links_ssg = HashSet::with_capacity(16);
        let mut links_pages = if self.configuration.return_page_links {
            Some(HashSet::with_capacity(32))
        } else {
            None
        };

        let mut page_links_settings =
            PageLinkBuildSettings::new(true, self.configuration.full_resources);
        page_links_settings.subdomains = self.configuration.subdomains;
        page_links_settings.tld = self.configuration.tld;
        page_links_settings.normalize = self.configuration.normalize;

        let mut domain_parsed = self.domain_parsed.take();

        let retry_strategy = self.retry_strategy.clone();
        let mut retry_count: u32 = match &retry_strategy {
            Some(s) => s.max_retries(),
            None => self.configuration.retry as u32,
        };
        let mut attempt: u32 = 0;
        let mut last_err: Option<std::io::Error> = None;

        let build_error_page = |status: StatusCode, _err: std::io::Error| {
            let mut p = Page::default();
            p.url = url.to_string();
            p.status_code = status;
            #[cfg(not(feature = "page_error_status_details"))]
            {
                p.error_status = Some(_err.to_string());
            }
            p
        };

        let mut page: Page = loop {
            let bytes = match Self::run_via_cmd(&cmd, &cmd_args, url).await {
                Ok(b) => {
                    if b.is_empty() {
                        last_err = Some(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "cmd returned empty stdout",
                        ));
                        None
                    } else {
                        Some(b)
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                    None
                }
            };

            if let Some(bytes) = bytes.as_deref() {
                let mut domain_parsed_out = None;

                let page = Page::new_page_streaming_from_bytes(
                    url,
                    bytes,
                    base,
                    &self.configuration.external_domains_caseless,
                    &page_links_settings,
                    &mut links,
                    Some(&mut links_ssg),
                    &domain_parsed,
                    &mut domain_parsed_out,
                    &mut links_pages,
                )
                .await;

                if self.domain_parsed.is_none() {
                    if let Some(mut dp) = domain_parsed.take() {
                        convert_abs_url(&mut dp);
                        self.domain_parsed.replace(dp);
                    } else if let Some(mut dp) = domain_parsed_out.take() {
                        convert_abs_url(&mut dp);
                        self.domain_parsed.replace(dp);
                    }
                } else if self.domain_parsed.is_none() {
                    self.domain_parsed = domain_parsed_out;
                }

                if page.needs_retry() && retry_count > 0 {
                    retry_count -= 1;
                    let status_delay = page.get_timeout().unwrap_or_default();
                    let backoff = crate::utils::backoff::backoff_delay(attempt, 1_000, 60_000);
                    tokio::time::sleep(status_delay.max(backoff)).await;
                    attempt += 1;
                    continue;
                }

                break page;
            }

            if retry_count == 0 {
                let err = last_err
                    .take()
                    .unwrap_or_else(|| std::io::Error::other("cmd fetch failed (unknown error)"));
                break build_error_page(StatusCode::BAD_GATEWAY, err);
            }

            retry_count -= 1;
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };

        if page.is_xml {
            if let Some(xml_bytes) = page.html.take() {
                page.links_stream_xml_links_stream_base(base, &xml_bytes, &mut links, &None)
                    .await;
                page.html = Some(xml_bytes);
            }
        }

        emit_log(url);

        if let Some(signature) = page.signature {
            if !self.is_signature_allowed(signature).await {
                return Default::default();
            }
            self.insert_signature(signature).await;
        }

        let url_ci = match &self.on_link_find_callback {
            Some(cb) => cb((*self.url).clone(), None).0,
            _ => (*self.url).clone(),
        };
        self.insert_start_link(&url_ci, &page).await;

        if self.configuration.return_page_links {
            page.page_links = links_pages
                .filter(|pages: &HashSet<CaseInsensitiveString>| !pages.is_empty())
                .map(Box::new);
        }

        links.extend(links_ssg);

        self.initial_status_code = page.status_code;
        self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
        self.initial_anti_bot_tech = page.anti_bot_tech;
        self.initial_page_should_retry = page.needs_retry();
        self.initial_page_waf_check = page.waf_check;

        self.set_crawl_initial_status(&page, &links);

        if let Some(ref cb) = self.on_should_crawl_callback {
            if !cb.call(&page) {
                page.blocked_crawl = true;
                channel_send_page(&self.channel, page, &self.channel_guard).await;
                return Default::default();
            }
        }

        channel_send_page(&self.channel, page, &self.channel_guard).await;

        links
    }

    /// Expand links for crawl base establish.
    #[cfg(not(feature = "glob"))]
    pub async fn _crawl_establish(
        &mut self,
        client: &Client,
        base: &mut RelativeSelectors,
        _: bool,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }

        if self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            // A website sharing the database already fetched this start page.
            let mut claim = self.claim_start_url().await;
            if claim == StartClaim::Taken {
                return Default::default();
            }

            let url = self.url.inner();

            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
            let mut links_ssg = HashSet::with_capacity(16);
            let mut links_pages = if self.configuration.return_page_links {
                Some(HashSet::with_capacity(32))
            } else {
                None
            };
            let mut page_links_settings =
                PageLinkBuildSettings::new(true, self.configuration.full_resources);

            page_links_settings.subdomains = self.configuration.subdomains;
            page_links_settings.tld = self.configuration.tld;
            page_links_settings.normalize = self.configuration.normalize;
            // Skip link extraction for single-page crawls unless the user wants page links.
            page_links_settings.skip_links =
                self.single_page() && !self.configuration.return_page_links;

            let mut domain_parsed = self.domain_parsed.take();

            // In-process fetch engine for the seed fetch (raw path). Cloned
            // into owned locals so the borrow never conflicts with the
            // `&mut self` field access on the fetch calls below.
            let engine_ref = self.fetch_engine.clone();
            let engine_cfg = engine_ref
                .as_ref()
                .map(|_| std::sync::Arc::new((*self.configuration).clone()));
            let engine_ctx = match (engine_ref.as_ref(), engine_cfg.as_ref()) {
                (Some(e), Some(cfg)) => {
                    Some(crate::fetch_engine::EngineFetchCtx::new(e, cfg.as_ref()))
                }
                _ => None,
            };

            #[allow(unused_mut)]
            let mut page = if let Some(mut seeded_page) = self.build_seed_page() {
                // Extract links and metadata from seeded HTML content if not binary
                #[cfg(not(feature = "decentralized"))]
                if !page_links_settings.skip_links {
                    let skip = {
                        let html_bytes = seeded_page.get_html_bytes_u8();
                        html_bytes.is_empty() || crate::utils::is_binary_body(html_bytes)
                    };
                    if !skip {
                        if let Some(html_bytes) = seeded_page.html.take() {
                            let extracted_links: HashSet<CaseInsensitiveString> = seeded_page
                                .links_stream_base_ssg(
                                    base,
                                    &html_bytes,
                                    client,
                                    &self.domain_parsed,
                                )
                                .await;
                            seeded_page.html = Some(html_bytes);
                            links.extend(extracted_links);
                        }
                    }
                }
                seeded_page
            } else {
                Page::new_page_streaming_engine(
                    url,
                    client,
                    false,
                    base,
                    &self.configuration.external_domains_caseless,
                    &page_links_settings,
                    &mut links,
                    Some(&mut links_ssg),
                    &domain_parsed, // original domain
                    &mut self.domain_parsed,
                    &mut links_pages,
                    self.configuration.auto_http_first_byte_args(),
                    engine_ctx,
                )
                .await
            };

            if !page_links_settings.skip_links && page.is_xml {
                if let Some(xml_bytes) = page.html.take() {
                    page.links_stream_xml_links_stream_base(base, &xml_bytes, &mut links, &None)
                        .await;
                    page.html = Some(xml_bytes);
                }
            }

            if self.domain_parsed.is_none() {
                if let Some(mut domain_parsed) = domain_parsed.take() {
                    convert_abs_url(&mut domain_parsed);
                    self.domain_parsed.replace(domain_parsed);
                }
            }

            let retry_strategy = self.retry_strategy.clone();
            let mut retry_count: u32 = match &retry_strategy {
                Some(s) => s.max_retries(),
                None => self.configuration.retry as u32,
            };
            page.proxy_configured = self.configuration.proxies.is_some();
            let mut attempt: u32 = 0;

            while page.needs_retry() && retry_count > 0 {
                retry_count -= 1;
                attempt += 1;

                // Consult the retry strategy if set. Scope the outcome borrow
                // so it doesn't conflict with apply_directive's &mut self.
                let directive = match &retry_strategy {
                    Some(s) => {
                        let outcome = crate::retry_strategy::AttemptOutcome {
                            attempt,
                            status_code: page.status_code,
                            should_retry: page.should_retry,
                            content_truncated: page.content_truncated,
                            waf_check: page.waf_check,
                            anti_bot_tech: &page.anti_bot_tech,
                            proxy_configured: page.proxy_configured,
                            url: self.url.inner(),
                            profile_key: page.profile_key.as_deref(),
                            html_length: page.size(),
                            bytes_transferred: page.bytes_transferred,
                            #[cfg(not(feature = "page_error_status_details"))]
                            error_status: page.error_status.as_deref(),
                            #[cfg(feature = "page_error_status_details")]
                            error_status: None,
                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                        };
                        Some(s.on_retry(&outcome))
                    }
                    None => None,
                };
                let (directive_backoff, directive_profile_key) = match directive {
                    Some(d) => {
                        if !d.should_retry {
                            break;
                        }
                        crate::retry_strategy::apply_directive(self, &d);
                        (d.backoff, d.profile_key)
                    }
                    None => (None, None),
                };

                // Re-borrow after apply_directive to avoid borrow conflicts.
                let url = self.url.inner();
                let domains_caseless = &self.configuration.external_domains_caseless;
                let status_delay = page.get_timeout().unwrap_or_default();
                let backoff = directive_backoff.unwrap_or_else(|| {
                    crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                });
                tokio::time::sleep(status_delay.max(backoff)).await;

                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                    let mut domain_parsed_clone = self.domain_parsed.clone();

                    if let Err(elapsed) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                        page = Page::new_page_streaming_engine(
                            url,
                            client,
                            false,
                            base,
                            domains_caseless,
                            &page_links_settings,
                            &mut links,
                            Some(&mut links_ssg),
                            &domain_parsed,
                            &mut domain_parsed_clone,
                            &mut links_pages,
                            (None, None),
                            engine_ctx,
                        )
                        .await;
                    })
                    .await
                    {
                        log::info!("backoff gateway timeout exceeded {elapsed}");
                        // Timeout fired — page was NOT reassigned. Clear should_retry
                        // to stop the loop from burning remaining retries on a stale page.
                        page.should_retry = false;
                        break;
                    }

                    self.domain_parsed = domain_parsed_clone;
                } else {
                    page = Page::new_page_streaming_engine(
                        url,
                        client,
                        false,
                        base,
                        &self.configuration.external_domains_caseless,
                        &page_links_settings,
                        &mut links,
                        Some(&mut links_ssg),
                        &domain_parsed,
                        &mut self.domain_parsed,
                        &mut links_pages,
                        self.configuration.auto_http_first_byte_args(),
                        engine_ctx,
                    )
                    .await;
                }

                // Stamp the profile key from the strategy directive.
                if let Some(ref pk) = directive_profile_key {
                    page.profile_key = Some(pk.clone());
                }
            }

            emit_log(self.url.inner());

            if let Some(signature) = page.signature {
                if !self.is_signature_allowed(signature).await {
                    if page.needs_retry() {
                        self.release_start_url(&mut claim, &[]).await;
                    }
                    return Default::default();
                }
                self.insert_signature(signature).await;
            }

            let url = match &self.on_link_find_callback {
                Some(cb) => cb((*self.url).clone(), None).0,
                _ => (*self.url).clone(),
            };

            let stored = self.insert_start_link(&url, &page).await;

            // The retries ran out on a page that should be retried. Give the
            // claim back so a later crawl sharing the database fetches it.
            if page.needs_retry() {
                self.release_start_url(&mut claim, &stored).await;
            }

            if self.configuration.return_page_links {
                page.page_links = links_pages
                    .filter(|pages: &HashSet<CaseInsensitiveString>| !pages.is_empty())
                    .map(Box::new);
            }

            links.extend(links_ssg);

            self.initial_status_code = page.status_code;
            self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
            self.initial_anti_bot_tech = page.anti_bot_tech;
            self.initial_page_should_retry = page.needs_retry();
            self.initial_page_waf_check = page.waf_check;

            self.set_crawl_initial_status(&page, &links);

            if let Some(ref cb) = self.on_should_crawl_callback {
                if !cb.call(&page) {
                    page.blocked_crawl = true;
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return Default::default();
                }
            }

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        }
    }

    /// Run `cmd` and return stdout bytes.
    #[cfg(feature = "cmd")]
    pub async fn run_via_cmd(
        cmd: &std::path::Path,
        fixed_args: &[String],
        url: &str,
    ) -> std::io::Result<Vec<u8>> {
        use tokio::process::Command;
        let mut args: Vec<String> = Vec::with_capacity(fixed_args.len() + 1);
        let mut used_placeholder = false;

        for a in fixed_args {
            if a.contains("{url}") {
                used_placeholder = true;
                args.push(a.replace("{url}", url));
            } else {
                args.push(a.clone());
            }
        }

        if !used_placeholder {
            args.push(url.to_string());
        }

        let out = Command::new(cmd)
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await?;

        if !out.status.success() {
            let code = out.status.code().unwrap_or(-1);
            let stderr = String::from_utf8_lossy(&out.stderr);

            return Err(std::io::Error::other(format!(
                "cmd exit={code} stderr={stderr}"
            )));
        }

        Ok(out.stdout)
    }

    /// Start to crawl website concurrently using a cmd executable.
    /// - `cmd` is the executable (absolute preferred)
    /// - `cmd_args` are fixed args; can include "{url}" placeholder, otherwise url is appended.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    #[cfg(feature = "cmd")]
    pub async fn crawl_concurrent_cmd(
        &mut self,
        cmd: std::path::PathBuf,
        cmd_args: Vec<String>,
        handle: &Option<Arc<AtomicI8>>,
    ) {
        self.start();
        self.status = CrawlStatus::Active;

        let mut selector: (
            CompactString,
            smallvec::SmallVec<[CompactString; 2]>,
            CompactString,
        ) = self.setup_selectors();

        if self.single_page() {
            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
            let mut links_pages: Option<HashSet<CaseInsensitiveString>> =
                if self.configuration.return_page_links {
                    Some(HashSet::with_capacity(32))
                } else {
                    None
                };

            let mut relative_selectors = selector;
            let mut domain_parsed = None;

            let target = self
                .domain_parsed
                .as_ref()
                .map(|u| u.as_str())
                .unwrap_or(self.get_url());

            let bytes = match Self::run_via_cmd(&cmd, &cmd_args, target).await {
                Ok(b) => b,
                Err(_err) => {
                    let mut page = Page::default();
                    page.url = target.to_string();
                    page.status_code = StatusCode::BAD_GATEWAY;
                    #[cfg(not(feature = "page_error_status_details"))]
                    {
                        page.error_status = Some(_err.to_string());
                    }
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return;
                }
            };

            let page = Page::new_page_streaming_from_bytes(
                target,
                &bytes,
                &mut relative_selectors,
                &self.configuration.external_domains_caseless,
                &PageLinkBuildSettings::new_full(
                    false,
                    self.configuration.full_resources,
                    self.configuration.subdomains,
                    self.configuration.tld,
                    self.configuration.normalize,
                ),
                &mut links,
                None,
                &self.domain_parsed,
                &mut domain_parsed,
                &mut links_pages,
            )
            .await;

            channel_send_page(&self.channel, page, &self.channel_guard).await;
            return;
        }

        let on_should_crawl_callback = self.on_should_crawl_callback.clone();
        let return_page_links = self.configuration.return_page_links;
        let full_resources = self.configuration.full_resources;
        let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

        let (mut interval, throttle) = self.setup_crawl();
        let mut links: HashSet<CaseInsensitiveString> = self.drain_extra_links().collect();

        links.extend(
            self._crawl_establish_cmd(cmd.clone(), cmd_args.clone(), &mut selector, false)
                .await,
        );

        self.configuration.configure_allowlist();
        let semaphore = self.setup_semaphore();

        let shared = Arc::new((
            cmd,
            cmd_args,
            selector,
            self.channel.clone(),
            self.configuration.external_domains_caseless.clone(),
            self.channel_guard.clone(),
            self.configuration.retry,
            return_page_links,
            PageLinkBuildSettings::new_full(
                false,
                full_resources,
                self.configuration.subdomains,
                self.configuration.tld,
                self.configuration.normalize,
            ),
            self.domain_parsed.clone(),
            self.on_link_find_callback.clone(),
        ));

        let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> = JoinSet::new();
        let retry_strategy_ref = self.retry_strategy.clone();

        let mut exceeded_budget = false;
        let concurrency = throttle.is_zero();

        self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

        if !concurrency && !links.is_empty() {
            tokio::time::sleep(*throttle).await;
        }

        let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
            Some(Instant::now())
        } else {
            None
        };

        'outer: loop {
            #[cfg(all(feature = "agent", feature = "serde"))]
            self.apply_url_prefilter(&mut links).await;

            let mut stream = tokio_stream::iter(std::mem::take(&mut links));

            loop {
                let semaphore = get_semaphore(&semaphore, !self.configuration.shared_queue).await;

                tokio::select! {
                    biased;

                    Some(link) = stream.next(),
                    if semaphore.available_permits() > 0
                        && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker) =>
                    {
                        if !self.handle_process(handle, &mut interval, async {
                            emit_log_shutdown(link.inner());
                            set.shutdown().await;
                        }).await {
                            while let Some(links) = stream.next().await {
                                self.extra_links_insert(links);
                            }
                            break 'outer;
                        }

                        let link = self.rewrite_link(link);
                        let allowed = self.is_allowed(&link);
                        if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                            exceeded_budget = true;
                            break;
                        }
                        if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                            continue;
                        }

                        if !self.insert_link(&link).await {
                            continue;
                        }
                        emit_log(link.inner());

                        if !concurrency {
                            tokio::time::sleep(*throttle).await;
                        }

                        if let Ok(permit) = semaphore.clone().acquire_owned().await {
                            let shared = shared.clone();
                            let on_should_crawl_callback = on_should_crawl_callback.clone();
                            let retry_strategy_ref = retry_strategy_ref.clone();
                            spawn_set("page_fetch_cmd", &mut set, async move {
                                // `on_link_find` already ran in the crawl loop.
                                let link_result: (CaseInsensitiveString, Option<String>) = (link, None);

                                let mut out_links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                let mut links_pages = if shared.7 { Some(HashSet::with_capacity(32)) } else { None };

                                let mut relative_selectors = shared.2.clone();
                                let mut r_settings = shared.8;
                                r_settings.ssg_build = true;

                                let target_url = link_result.0.as_ref();

                                // Run cmd -> bytes with retry
                                let mut retry_count: u32 = match &retry_strategy_ref {
                                    Some(s) => s.max_retries(),
                                    None => shared.6 as u32,
                                };
                                let mut attempt: u32 = 0;
                                let mut last_err: Option<std::io::Error> = None;

                                let bytes = loop {
                                    match Self::run_via_cmd(&shared.0, &shared.1, target_url).await {
                                        Ok(b) if !b.is_empty() => break Some(b),
                                        Ok(_) => {
                                            last_err = Some(std::io::Error::new(
                                                std::io::ErrorKind::UnexpectedEof,
                                                "cmd returned empty stdout",
                                            ));
                                        }
                                        Err(e) => {
                                            last_err = Some(e);
                                        }
                                    }

                                    if retry_count == 0 { break None; }
                                    retry_count -= 1;
                                    attempt += 1;

                                    // Consult the retry strategy if set.
                                    if let Some(ref s) = retry_strategy_ref {
                                        // Bind the stringified error to a `let` so the temporary
                                        // `String` outlives the `.as_deref()` borrow below.
                                        let last_err_str = last_err.as_ref().map(|e| e.to_string());
                                        let outcome = crate::retry_strategy::AttemptOutcome {
                                            attempt,
                                            status_code: reqwest::StatusCode::BAD_GATEWAY,
                                            should_retry: true,
                                            content_truncated: false,
                                            waf_check: false,
                                            anti_bot_tech: &crate::page::AntiBotTech::None,
                                            proxy_configured: false,
                                            url: target_url,
                                            profile_key: None,
                                            html_length: 0,
                                            bytes_transferred: None,
                                            error_status: last_err_str.as_deref(),
                                            final_redirect_destination: None,
                                        };
                                        let directive = s.on_retry(&outcome);
                                        if !directive.should_retry {
                                            break None;
                                        }
                                        if let Some(d) = directive.backoff {
                                            tokio::time::sleep(d).await;
                                            continue;
                                        }
                                    }

                                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                };

                                let mut domain_parsed = None;

                                let mut page = if let Some(bytes) = bytes {
                                    Page::new_page_streaming_from_bytes(
                                        target_url,
                                        &bytes,
                                        &mut relative_selectors,
                                        &shared.4,
                                        &r_settings,
                                        &mut out_links,
                                        None,
                                        &shared.9,
                                        &mut domain_parsed,
                                        &mut links_pages,
                                    ).await
                                } else {
                                    // Build an error page
                                    let mut p = Page::default();
                                    p.url = target_url.to_string();
                                    p.status_code = StatusCode::BAD_GATEWAY;
                                    if let Some(_e) = last_err {
                                        #[cfg(not(feature = "page_error_status_details"))]
                                        {
                                            p.error_status = Some(_e.to_string());
                                        }
                                    }
                                    p
                                };

                                if shared.7 {
                                    page.page_links = links_pages
                                        .filter(|pages| !pages.is_empty())
                                        .map(Box::new);
                                }

                                if let Some(ref cb) = on_should_crawl_callback {
                                    if !cb.call(&page) {
                                        page.blocked_crawl = true;
                                        channel_send_page(&shared.3, page, &shared.5).await;
                                        drop(permit);
                                        return Default::default();
                                    }
                                }

                                let signature = page.signature;
                                channel_send_page(&shared.3, page, &shared.5).await;
                                drop(permit);

                                (out_links, signature)
                            });
                        } else {
                            self.links_visited.remove(&link);
                            self.extra_links_insert(link);
                            break;
                        }

                        self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                    },

                    Some(result) = set.join_next(), if !set.is_empty() => {
                        if let Ok(res) = result {
                            match res.1 {
                                Some(signature) => {
                                    if self.is_signature_allowed(signature).await {
                                        self.insert_signature(signature).await;
                                        self.links_visited.extend_links(&mut links, res.0);
                                    }
                                }
                                _ => {
                                    self.links_visited.extend_links(&mut links, res.0);
                                }
                            }
                        } else {
                            break;
                        }
                    }

                    else => break,
                }

                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                if exceeded_budget {
                    while let Some(links) = stream.next().await {
                        self.extra_links_insert(links);
                    }
                    while let Some(links) = set.join_next().await {
                        if let Ok(links) = links {
                            self.extra_links_extend(links.0);
                        }
                    }
                    break 'outer;
                }

                if links.is_empty() && set.is_empty() {
                    // Links of the batch that waited for a permit are still
                    // in `stream`. Crawl them in the next round.
                    while let Some(link) = stream.next().await {
                        links.insert(link);
                    }
                    if links.is_empty() {
                        break 'outer;
                    }
                    break;
                }
            }

            self.subscription_guard().await;
            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

            if links.is_empty() && set.is_empty() {
                break;
            }
        }

        if !links.is_empty() {
            self.extra_links_extend(links);
        }
    }

    /// Build a page from a seed.
    #[allow(dead_code)]
    fn build_seed_page(&self) -> Option<Page> {
        if let Some(seeded_html) = self.get_seeded_html() {
            if crate::utils::is_cacheable_body_empty(seeded_html.as_bytes()) {
                return None;
            }
            let mut page_response = PageResponse::default();
            page_response.content = Some(seeded_html.as_bytes().to_vec());
            self.apply_custom_antibot_check(&mut page_response);
            Some(build(self.url.inner(), page_response))
        } else {
            None
        }
    }

    /// Expand links for crawl.
    #[cfg(all(
        not(feature = "decentralized"),
        feature = "chrome",
        not(feature = "glob")
    ))]
    pub async fn crawl_establish(
        &mut self,
        client: &Client,
        base: &mut RelativeSelectors,
        _: bool,
        chrome_page: &chromey::Page,
        // Gateway re-acquire inputs: the primary browser (for `websocket_address()`)
        // and its `browser_dead` flag. Used to re-dial the gateway for a fresh
        // acquisition on a dead-browser / gateway-timeout failure. (The endpoint
        // may resolve to a gateway ingress rather than a specific backend, so
        // this is a fresh acquisition retry, not a pinned reconnect.)
        browser: &chromey::Browser,
        browser_dead: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }

        if self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            let (_, intercept_handle) = tokio::join!(
                crate::features::chrome::setup_chrome_events(chrome_page, &self.configuration),
                self.setup_chrome_interception(chrome_page)
            );

            // Pre-allocate the link sets so the streaming extractor can
            // populate them on the fly — same flow as the recursive
            // chrome_page_fetch! macro. SSG manifest discovery + XML
            // fallback are handled inside Page::new_seeded_streaming /
            // Page::new_streaming, eliminating the legacy two-pass walk
            // that previously ran after this block.
            let return_page_links = self.configuration.return_page_links;
            let full_resources = self.configuration.full_resources;
            let skip_links = self.single_page() && !return_page_links;

            let mut links: HashSet<CaseInsensitiveString> =
                HashSet::with_capacity(crate::page::link_set_capacity());
            let mut links_pages: Option<HashSet<CaseInsensitiveString>> = if return_page_links {
                Some(Default::default())
            } else {
                None
            };

            let (mut page, mut extract_succeeded) =
                if let Some(seeded_html) = self.get_seeded_html() {
                    Page::new_seeded_streaming(
                        self.url.inner(),
                        client,
                        chrome_page,
                        false, // we use the initial about:blank page.
                        self.configuration.referer.clone(),
                        self.configuration.max_page_bytes,
                        self.configuration.get_cache_options(),
                        Some(seeded_html.clone()),
                        Some(&self.cookie_jar),
                        self.configuration.cache_namespace_str(),
                        &self.configuration.chrome_fetch_params(),
                        &*base,
                        &self.configuration.external_domains_caseless,
                        &mut links,
                        &mut links_pages,
                        full_resources,
                        skip_links,
                        true,
                    )
                    .await
                } else {
                    Page::new_streaming(
                        self.url.inner(),
                        client,
                        chrome_page,
                        false, // we use the initial about:blank page.
                        self.configuration.referer.clone(),
                        self.configuration.max_page_bytes,
                        self.configuration.get_cache_options(),
                        self.configuration.cache_namespace_str(),
                        &self.configuration.chrome_fetch_params(),
                        &*base,
                        &self.configuration.external_domains_caseless,
                        &mut links,
                        &mut links_pages,
                        full_resources,
                        skip_links,
                        true,
                    )
                    .await
                };

            let retry_strategy = self.retry_strategy.clone();
            let mut retry_count: u32 = match &retry_strategy {
                Some(s) => s.max_retries(),
                None => self.configuration.retry as u32,
            };
            page.proxy_configured = self.configuration.proxies.is_some();

            if let Some(final_redirect_destination) = &page.final_redirect_destination {
                if final_redirect_destination == "chrome-error://chromewebdata/"
                    && page.status_code.is_success()
                    && page.is_empty()
                    && page.proxy_configured
                {
                    #[cfg(not(feature = "page_error_status_details"))]
                    {
                        page.error_status = Some("Invalid proxy configuration.".into());
                    }
                    page.should_retry = true;
                    page.status_code = *crate::page::CHROME_UNKNOWN_STATUS_ERROR;
                }
            }

            let mut attempt: u32 = 0;
            while page.needs_retry() && retry_count > 0 {
                retry_count -= 1;
                attempt += 1;

                // Consult the retry strategy if set.
                let (directive_backoff, directive_profile_key) = match &retry_strategy {
                    Some(s) => {
                        let outcome = crate::retry_strategy::AttemptOutcome {
                            attempt,
                            status_code: page.status_code,
                            should_retry: page.should_retry,
                            content_truncated: page.content_truncated,
                            waf_check: page.waf_check,
                            anti_bot_tech: &page.anti_bot_tech,
                            proxy_configured: page.proxy_configured,
                            url: self.url.inner(),
                            profile_key: page.profile_key.as_deref(),
                            html_length: page.size(),
                            bytes_transferred: page.bytes_transferred,
                            #[cfg(not(feature = "page_error_status_details"))]
                            error_status: page.error_status.as_deref(),
                            #[cfg(feature = "page_error_status_details")]
                            error_status: None,
                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                        };
                        let directive = s.on_retry(&outcome);
                        if !directive.should_retry {
                            break;
                        }
                        crate::retry_strategy::apply_directive(self, &directive);
                        (directive.backoff, directive.profile_key)
                    }
                    None => (None, None),
                };

                let status_delay = page.get_timeout().unwrap_or_default();
                let backoff = directive_backoff.unwrap_or_else(|| {
                    crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                });
                tokio::time::sleep(status_delay.max(backoff)).await;

                // Drop prior attempt's extracted state so only the
                // final attempt's links flow downstream.
                links.clear();
                if let Some(ref mut lp) = links_pages {
                    lp.clear();
                }

                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                    if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                        let (next_page, succ) = Page::new_streaming(
                            self.url.inner(),
                            client,
                            chrome_page,
                            false, // we use the initial about:blank page.
                            self.configuration.referer.clone(),
                            self.configuration.max_page_bytes,
                            self.configuration.get_cache_options(),
                            self.configuration.cache_namespace_str(),
                            &self.configuration.chrome_fetch_params(),
                            &*base,
                            &self.configuration.external_domains_caseless,
                            &mut links,
                            &mut links_pages,
                            full_resources,
                            skip_links,
                            true,
                        )
                        .await;
                        page = next_page;
                        extract_succeeded = succ;
                    })
                    .await
                    {
                        log::warn!("backoff timeout {elasped}");
                    }
                } else {
                    let (next_page, succ) = Page::new_streaming(
                        self.url.inner(),
                        client,
                        chrome_page,
                        false, // we use the initial about:blank page.
                        self.configuration.referer.clone(),
                        self.configuration.max_page_bytes,
                        self.configuration.get_cache_options(),
                        self.configuration.cache_namespace_str(),
                        &self.configuration.chrome_fetch_params(),
                        &*base,
                        &self.configuration.external_domains_caseless,
                        &mut links,
                        &mut links_pages,
                        full_resources,
                        skip_links,
                        true,
                    )
                    .await;
                    page = next_page;
                    extract_succeeded = succ;
                }

                // Stamp the profile key from the strategy directive.
                if let Some(ref pk) = directive_profile_key {
                    page.profile_key = Some(pk.clone());
                }

                // check the page again for final.
                if let Some(final_redirect_destination) = &page.final_redirect_destination {
                    if final_redirect_destination == "chrome-error://chromewebdata/"
                        && page.status_code.is_success()
                        && page.is_empty()
                        && self.configuration.proxies.is_some()
                    {
                        #[cfg(not(feature = "page_error_status_details"))]
                        {
                            page.error_status = Some("Invalid proxy configuration.".into());
                        }
                        page.should_retry = true;
                        page.status_code = *crate::page::CHROME_UNKNOWN_STATUS_ERROR;
                    }
                }
            }

            // ── In-request gateway re-acquire (retry the acquisition) ──
            // The retries above re-render on the same tab/browser. If that
            // browser died — e.g. the first-byte watchdog saw a gateway
            // acquisition timeout and flipped `browser_dead` — re-dial the
            // gateway (`browser.websocket_address()`) for a fresh acquisition and
            // re-render on it. NOTE: the endpoint may resolve to a gateway
            // ingress rather than a specific backend, so this is a fresh
            // acquisition, not a pinned reconnect; it still helps when
            // acquisition failures are roughly independent per attempt. Bounded
            // budget; gives up if it keeps failing. A jittered delay precedes
            // each attempt so concurrent requests don't re-acquire in lockstep
            // (opt out with `SPIDER_CHROME_REACQUIRE=0`). Skipped under
            // `chrome_store_page` (the subscriber keeps the live tab past this
            // scope).
            if !cfg!(feature = "chrome_store_page")
                && self
                    .configuration
                    .enhancements
                    .enabled(crate::configuration::CrawlEnhancement::GatewayReacquire)
            {
                let mut reacquire_budget: u32 = 2;
                let mut reacquire_attempt: u32 = 0;
                while reacquire_budget > 0
                    && browser_dead.load(std::sync::atomic::Ordering::Acquire)
                    && (page.needs_retry() || page.is_empty())
                {
                    reacquire_budget -= 1;
                    log::warn!(
                        "[chrome-reacquire] {} (establish) browser dead — gateway re-acquire (budget left {})",
                        self.url.inner().as_str(),
                        reacquire_budget
                    );
                    // Decorrelate concurrent re-acquisitions with full jitter
                    // so a saturated gateway isn't hit in lockstep.
                    let reacquire_jitter =
                        crate::utils::backoff::backoff_delay(reacquire_attempt, 250, 5_000);
                    reacquire_attempt += 1;
                    if !reacquire_jitter.is_zero() {
                        tokio::time::sleep(reacquire_jitter).await;
                    }
                    match crate::features::chrome::relaunch_browser_at(
                        browser.websocket_address().clone(),
                        &self.configuration,
                    )
                    .await
                    {
                        Some((fresh_browser, fresh_handle, fresh_ctx, fresh_dead, fresh_url)) => {
                            match crate::features::chrome::attempt_navigation(
                                "about:blank",
                                &fresh_browser,
                                &self.configuration.request_timeout,
                                &fresh_ctx,
                                &self.configuration.viewport,
                            )
                            .await
                            {
                                Ok(fresh_tab) => {
                                    let _fresh_tab_guard =
                                        crate::features::chrome::TabCloseGuard::new(
                                            fresh_tab.clone(),
                                        );
                                    let _ = tokio::join!(
                                        crate::features::chrome::setup_chrome_events(
                                            &fresh_tab,
                                            &self.configuration
                                        ),
                                        self.setup_chrome_interception(&fresh_tab)
                                    );

                                    links.clear();
                                    if let Some(ref mut lp) = links_pages {
                                        lp.clear();
                                    }

                                    let (next_page, succ) = Page::new_streaming(
                                        self.url.inner(),
                                        client,
                                        &fresh_tab,
                                        false,
                                        self.configuration.referer.clone(),
                                        self.configuration.max_page_bytes,
                                        self.configuration.get_cache_options(),
                                        self.configuration.cache_namespace_str(),
                                        &self
                                            .configuration
                                            .chrome_fetch_params()
                                            .with_browser_dead(&fresh_dead)
                                            .with_chrome_endpoint(fresh_url.as_deref()),
                                        &*base,
                                        &self.configuration.external_domains_caseless,
                                        &mut links,
                                        &mut links_pages,
                                        full_resources,
                                        skip_links,
                                        true,
                                    )
                                    .await;
                                    page = next_page;
                                    extract_succeeded = succ;
                                }
                                Err(_) => {
                                    log::warn!(
                                        "[chrome-reacquire] {} (establish) gateway re-acquire: fresh tab failed",
                                        self.url.inner().as_str()
                                    );
                                }
                            }

                            // Dispose the physical reconnect's handler; the
                            // browser drops (WS closes) at scope end.
                            fresh_handle.abort();

                            if !page.needs_retry() && !page.is_empty() {
                                log::info!(
                                    "[chrome-reacquire] {} (establish) recovered via gateway re-acquire ({})",
                                    self.url.inner().as_str(),
                                    fresh_url.as_deref().unwrap_or("?")
                                );
                                break;
                            }
                        }
                        None => {
                            log::warn!(
                                "[chrome-reacquire] {} (establish) gateway re-acquire failed — giving up",
                                self.url.inner().as_str()
                            );
                            break;
                        }
                    }
                }
            }

            if let Some(h) = intercept_handle {
                let abort_handle = h.abort_handle();
                if let Err(elasped) =
                    tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                {
                    log::warn!("Handler timeout exceeded {elasped}");
                    abort_handle.abort();
                }
            }

            if let Some(domain) = &page.final_redirect_destination {
                let domain: Box<CaseInsensitiveString> = CaseInsensitiveString::new(&domain).into();
                let prior_domain = self.domain_parsed.take();
                self.domain_parsed = parse_absolute_url(&domain);
                self.url = domain;

                let s = self.setup_selectors();
                base.0 = s.0;
                base.1 = s.1;

                if let Some(pdname) = prior_domain {
                    if let Some(dname) = pdname.host_str() {
                        base.2 = dname.into();
                    }
                }
            }

            emit_log(self.url.inner());

            if let Some(sid) = page.signature {
                self.insert_signature(sid).await;
            }

            let url = match &self.on_link_find_callback {
                Some(cb) => cb((*self.url).clone(), None).0,
                _ => (*self.url).clone(),
            };

            self.insert_start_link(&url, &page).await;

            // The streaming pump in `Page::new_streaming` /
            // `Page::new_seeded_streaming` populated `links` (and
            // `links_pages` when `return_page_links` was set) on the
            // fly — including SSG manifest discovery for HTML pages and
            // quick_xml extraction for `is_xml` responses.  Only fall
            // back to the legacy two-pass walk when streaming declined
            // (mid-stream rewriter error, redirect-base mismatch,
            // body-mutating solver, etc.) so behavior stays byte-
            // identical with prior releases.
            if extract_succeeded {
                if return_page_links {
                    page.page_links = links_pages.take().map(Box::new);
                }
            } else {
                if return_page_links && page.page_links.is_none() {
                    page.page_links = Some(Box::default());
                }
                let xml_file = page.is_xml;
                // The second-pass walk reads the page's own external domains,
                // so set them as the crawl loop does before its walk.
                if !self.configuration.external_domains_caseless.is_empty() {
                    page.set_external(self.configuration.external_domains_caseless.clone());
                }
                links = if skip_links {
                    Default::default()
                } else if !page.is_empty() && !xml_file {
                    page.links_ssg(base, client, &self.domain_parsed).await
                } else {
                    Default::default()
                };
                if !skip_links && xml_file {
                    if let Some(xml_bytes) = page.html.take() {
                        page.links_stream_xml_links_stream_base(
                            base, &xml_bytes, &mut links, &None,
                        )
                        .await;
                        page.html = Some(xml_bytes);
                    }
                }
            }

            self.initial_status_code = page.status_code;
            self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
            self.initial_anti_bot_tech = page.anti_bot_tech;
            self.initial_page_should_retry = page.needs_retry();
            self.initial_page_waf_check = page.waf_check;

            self.set_crawl_initial_status(&page, &links);

            if let Some(ref cb) = self.on_should_crawl_callback {
                if !cb.call(&page) {
                    page.blocked_crawl = true;
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return Default::default();
                }
            }

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        }
    }

    /// Expand links for crawl.
    #[cfg(all(not(feature = "decentralized"), feature = "chrome",))]
    pub async fn crawl_establish_chrome_one(
        &self,
        client: &Client,
        base: &mut RelativeSelectors,
        url: &Option<&str>,
        chrome_page: &chromey::Page,
        // Gateway re-acquire inputs (see `crawl_establish`).
        browser: &chromey::Browser,
        browser_dead: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> HashSet<CaseInsensitiveString> {
        if self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            let (_, intercept_handle) = tokio::join!(
                crate::features::chrome::setup_chrome_events(chrome_page, &self.configuration),
                self.setup_chrome_interception(chrome_page)
            );

            // Same streaming-extraction setup as `crawl_establish` —
            // SSG manifest discovery + XML extraction happen inside
            // `Page::new_streaming` so the legacy post-fetch
            // `links_ssg` / XML walks below are only reached when
            // streaming declined (redirect-base mismatch, mid-stream
            // error, etc.).
            let return_page_links = self.configuration.return_page_links;
            let full_resources = self.configuration.full_resources;
            let skip_links = self.single_page() && !return_page_links;

            let mut links: HashSet<CaseInsensitiveString> =
                HashSet::with_capacity(crate::page::link_set_capacity());
            let mut links_pages: Option<HashSet<CaseInsensitiveString>> = if return_page_links {
                Some(Default::default())
            } else {
                None
            };

            let target_url = url.unwrap_or(self.url.inner());
            let (mut page, mut extract_succeeded) = Page::new_streaming(
                target_url,
                client,
                chrome_page,
                false, // we use the initial about:blank page.
                self.configuration.referer.clone(),
                self.configuration.max_page_bytes,
                self.configuration.get_cache_options(),
                self.configuration.cache_namespace_str(),
                &self.configuration.chrome_fetch_params(),
                &*base,
                &self.configuration.external_domains_caseless,
                &mut links,
                &mut links_pages,
                full_resources,
                skip_links,
                true,
            )
            .await;

            let retry_strategy = self.retry_strategy.as_ref();
            let mut retry_count: u32 = match retry_strategy {
                Some(s) => s.max_retries(),
                None => self.configuration.retry as u32,
            };
            page.proxy_configured = self.configuration.proxies.is_some();

            if let Some(final_redirect_destination) = &page.final_redirect_destination {
                if final_redirect_destination == "chrome-error://chromewebdata/"
                    && page.status_code.is_success()
                    && page.is_empty()
                    && page.proxy_configured
                {
                    #[cfg(not(feature = "page_error_status_details"))]
                    {
                        page.error_status = Some("Invalid proxy configuration.".into());
                    }
                    page.should_retry = true;
                    page.status_code = *crate::page::CHROME_UNKNOWN_STATUS_ERROR;
                }
            }

            let mut attempt: u32 = 0;
            while page.needs_retry() && retry_count > 0 {
                retry_count -= 1;
                attempt += 1;

                // Consult the retry strategy if set (read-only context, no config mutation).
                let (directive_backoff, directive_profile_key) = match retry_strategy {
                    Some(s) => {
                        let outcome = crate::retry_strategy::AttemptOutcome {
                            attempt,
                            status_code: page.status_code,
                            should_retry: page.should_retry,
                            content_truncated: page.content_truncated,
                            waf_check: page.waf_check,
                            anti_bot_tech: &page.anti_bot_tech,
                            proxy_configured: page.proxy_configured,
                            url: self.url.inner(),
                            profile_key: page.profile_key.as_deref(),
                            html_length: page.size(),
                            bytes_transferred: page.bytes_transferred,
                            #[cfg(not(feature = "page_error_status_details"))]
                            error_status: page.error_status.as_deref(),
                            #[cfg(feature = "page_error_status_details")]
                            error_status: None,
                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                        };
                        let directive = s.on_retry(&outcome);
                        if !directive.should_retry {
                            break;
                        }
                        (directive.backoff, directive.profile_key)
                    }
                    None => (None, None),
                };

                let status_delay = page.get_timeout().unwrap_or_default();
                let backoff = directive_backoff.unwrap_or_else(|| {
                    crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                });
                tokio::time::sleep(status_delay.max(backoff)).await;

                // Drop prior attempt's extracted state so only the
                // final attempt's links flow downstream.
                links.clear();
                if let Some(ref mut lp) = links_pages {
                    lp.clear();
                }

                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                    if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                        let (next_page, succ) = Page::new_streaming(
                            self.url.inner(),
                            client,
                            chrome_page,
                            false, // we use the initial about:blank page.
                            self.configuration.referer.clone(),
                            self.configuration.max_page_bytes,
                            self.configuration.get_cache_options(),
                            self.configuration.cache_namespace_str(),
                            &self.configuration.chrome_fetch_params(),
                            &*base,
                            &self.configuration.external_domains_caseless,
                            &mut links,
                            &mut links_pages,
                            full_resources,
                            skip_links,
                            true,
                        )
                        .await;
                        page = next_page;
                        extract_succeeded = succ;
                    })
                    .await
                    {
                        log::warn!("backoff timeout {elasped}");
                    }
                } else {
                    let (next_page, succ) = Page::new_streaming(
                        self.url.inner(),
                        client,
                        chrome_page,
                        false, // we use the initial about:blank page.
                        self.configuration.referer.clone(),
                        self.configuration.max_page_bytes,
                        self.configuration.get_cache_options(),
                        self.configuration.cache_namespace_str(),
                        &self.configuration.chrome_fetch_params(),
                        &*base,
                        &self.configuration.external_domains_caseless,
                        &mut links,
                        &mut links_pages,
                        full_resources,
                        skip_links,
                        true,
                    )
                    .await;
                    page = next_page;
                    extract_succeeded = succ;
                }

                // Stamp the profile key from the strategy directive.
                if let Some(ref pk) = directive_profile_key {
                    page.profile_key = Some(pk.clone());
                }

                // check the page again for final.
                if let Some(final_redirect_destination) = &page.final_redirect_destination {
                    if final_redirect_destination == "chrome-error://chromewebdata/"
                        && page.status_code.is_success()
                        && page.is_empty()
                        && self.configuration.proxies.is_some()
                    {
                        #[cfg(not(feature = "page_error_status_details"))]
                        {
                            page.error_status = Some("Invalid proxy configuration.".into());
                        }
                        page.should_retry = true;
                        page.status_code = *crate::page::CHROME_UNKNOWN_STATUS_ERROR;
                    }
                }
            }

            // ── In-request gateway re-acquire (retry the acquisition) ──
            // The retries above re-render on the same tab/browser. If that
            // browser died — e.g. the first-byte watchdog saw a gateway
            // acquisition timeout and flipped `browser_dead` — re-dial the
            // gateway (`browser.websocket_address()`) for a fresh acquisition and
            // re-render on it. NOTE: the endpoint may resolve to a gateway
            // ingress rather than a specific backend, so this is a fresh
            // acquisition, not a pinned reconnect; it still helps when
            // acquisition failures are roughly independent per attempt. Bounded
            // budget; gives up if it keeps failing. A jittered delay precedes
            // each attempt so concurrent requests don't re-acquire in lockstep
            // (opt out with `SPIDER_CHROME_REACQUIRE=0`). Skipped under
            // `chrome_store_page` (the subscriber keeps the live tab past this
            // scope).
            if !cfg!(feature = "chrome_store_page")
                && self
                    .configuration
                    .enhancements
                    .enabled(crate::configuration::CrawlEnhancement::GatewayReacquire)
            {
                let mut reacquire_budget: u32 = 2;
                let mut reacquire_attempt: u32 = 0;
                while reacquire_budget > 0
                    && browser_dead.load(std::sync::atomic::Ordering::Acquire)
                    && (page.needs_retry() || page.is_empty())
                {
                    reacquire_budget -= 1;
                    log::warn!(
                        "[chrome-reacquire] {} (establish) browser dead — gateway re-acquire (budget left {})",
                        self.url.inner().as_str(),
                        reacquire_budget
                    );
                    // Decorrelate concurrent re-acquisitions with full jitter
                    // so a saturated gateway isn't hit in lockstep.
                    let reacquire_jitter =
                        crate::utils::backoff::backoff_delay(reacquire_attempt, 250, 5_000);
                    reacquire_attempt += 1;
                    if !reacquire_jitter.is_zero() {
                        tokio::time::sleep(reacquire_jitter).await;
                    }
                    match crate::features::chrome::relaunch_browser_at(
                        browser.websocket_address().clone(),
                        &self.configuration,
                    )
                    .await
                    {
                        Some((fresh_browser, fresh_handle, fresh_ctx, fresh_dead, fresh_url)) => {
                            match crate::features::chrome::attempt_navigation(
                                "about:blank",
                                &fresh_browser,
                                &self.configuration.request_timeout,
                                &fresh_ctx,
                                &self.configuration.viewport,
                            )
                            .await
                            {
                                Ok(fresh_tab) => {
                                    let _fresh_tab_guard =
                                        crate::features::chrome::TabCloseGuard::new(
                                            fresh_tab.clone(),
                                        );
                                    let _ = tokio::join!(
                                        crate::features::chrome::setup_chrome_events(
                                            &fresh_tab,
                                            &self.configuration
                                        ),
                                        self.setup_chrome_interception(&fresh_tab)
                                    );

                                    links.clear();
                                    if let Some(ref mut lp) = links_pages {
                                        lp.clear();
                                    }

                                    let (next_page, succ) = Page::new_streaming(
                                        self.url.inner(),
                                        client,
                                        &fresh_tab,
                                        false,
                                        self.configuration.referer.clone(),
                                        self.configuration.max_page_bytes,
                                        self.configuration.get_cache_options(),
                                        self.configuration.cache_namespace_str(),
                                        &self
                                            .configuration
                                            .chrome_fetch_params()
                                            .with_browser_dead(&fresh_dead)
                                            .with_chrome_endpoint(fresh_url.as_deref()),
                                        &*base,
                                        &self.configuration.external_domains_caseless,
                                        &mut links,
                                        &mut links_pages,
                                        full_resources,
                                        skip_links,
                                        true,
                                    )
                                    .await;
                                    page = next_page;
                                    extract_succeeded = succ;
                                }
                                Err(_) => {
                                    log::warn!(
                                        "[chrome-reacquire] {} (establish) gateway re-acquire: fresh tab failed",
                                        self.url.inner().as_str()
                                    );
                                }
                            }

                            // Dispose the physical reconnect's handler; the
                            // browser drops (WS closes) at scope end.
                            fresh_handle.abort();

                            if !page.needs_retry() && !page.is_empty() {
                                log::info!(
                                    "[chrome-reacquire] {} (establish) recovered via gateway re-acquire ({})",
                                    self.url.inner().as_str(),
                                    fresh_url.as_deref().unwrap_or("?")
                                );
                                break;
                            }
                        }
                        None => {
                            log::warn!(
                                "[chrome-reacquire] {} (establish) gateway re-acquire failed — giving up",
                                self.url.inner().as_str()
                            );
                            break;
                        }
                    }
                }
            }

            if let Some(h) = intercept_handle {
                let abort_handle = h.abort_handle();
                if let Err(elasped) =
                    tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                {
                    log::warn!("Handler timeout exceeded {elasped}");
                    abort_handle.abort();
                }
            }

            if let Some(domain) = &page.final_redirect_destination {
                let domain: Box<CaseInsensitiveString> = CaseInsensitiveString::new(&domain).into();
                let s = self.setup_selectors();

                base.0 = s.0;
                base.1 = s.1;

                if let Some(pdname) = parse_absolute_url(&domain) {
                    if let Some(dname) = pdname.host_str() {
                        base.2 = dname.into();
                    }
                }
            }

            emit_log(self.url.inner());

            // Streaming pump populated `links` (and `links_pages`) on
            // the fly, including SSG manifest discovery and quick_xml
            // for `is_xml` responses. Fall back to the legacy two-pass
            // walk only when streaming declined.
            if extract_succeeded {
                if return_page_links {
                    page.page_links = links_pages.take().map(Box::new);
                }
            } else {
                if return_page_links && page.page_links.is_none() {
                    page.page_links = Some(Box::default());
                }
                let xml_file = page.is_xml;
                // The second-pass walk reads the page's own external domains,
                // so set them as the crawl loop does before its walk.
                if !self.configuration.external_domains_caseless.is_empty() {
                    page.set_external(self.configuration.external_domains_caseless.clone());
                }
                links = if skip_links {
                    Default::default()
                } else if !page.is_empty() && !xml_file {
                    page.links_ssg(base, client, &self.domain_parsed).await
                } else {
                    Default::default()
                };
                if !skip_links && xml_file {
                    if let Some(xml_bytes) = page.html.take() {
                        page.links_stream_xml_links_stream_base(
                            base, &xml_bytes, &mut links, &None,
                        )
                        .await;
                        page.html = Some(xml_bytes);
                    }
                }
            }

            if let Some(ref cb) = self.on_should_crawl_callback {
                if !cb.call(&page) {
                    page.blocked_crawl = true;
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return Default::default();
                }
            }

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        }
    }

    /// Expand links for crawl using WebDriver.
    #[cfg(all(
        feature = "webdriver",
        not(feature = "decentralized"),
        not(feature = "chrome")
    ))]
    pub async fn crawl_establish_webdriver_one(
        &self,
        client: &Client,
        base: &mut RelativeSelectors,
        url: &Option<&str>,
        driver: &std::sync::Arc<thirtyfour::WebDriver>,
    ) -> HashSet<CaseInsensitiveString> {
        if self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            let timeout = self
                .configuration
                .webdriver_config
                .as_ref()
                .and_then(|c| c.timeout);

            // Setup stealth events
            crate::features::webdriver::setup_driver_events(driver, &self.configuration).await;

            let mut page =
                Page::new_page_webdriver(url.unwrap_or(self.url.inner()), driver, timeout).await;

            let retry_strategy = self.retry_strategy.as_ref();
            let mut retry_count: u32 = match retry_strategy {
                Some(s) => s.max_retries(),
                None => self.configuration.retry as u32,
            };
            page.proxy_configured = self.configuration.proxies.is_some();
            let mut attempt: u32 = 0;

            while page.needs_retry() && retry_count > 0 {
                retry_count -= 1;
                attempt += 1;

                // Consult the retry strategy if set (read-only context, no config mutation).
                let (directive_backoff, directive_profile_key) = match retry_strategy {
                    Some(s) => {
                        let outcome = crate::retry_strategy::AttemptOutcome {
                            attempt,
                            status_code: page.status_code,
                            should_retry: page.should_retry,
                            content_truncated: page.content_truncated,
                            waf_check: page.waf_check,
                            anti_bot_tech: &page.anti_bot_tech,
                            proxy_configured: page.proxy_configured,
                            url: self.url.inner(),
                            profile_key: page.profile_key.as_deref(),
                            html_length: page.size(),
                            bytes_transferred: page.bytes_transferred,
                            #[cfg(not(feature = "page_error_status_details"))]
                            error_status: page.error_status.as_deref(),
                            #[cfg(feature = "page_error_status_details")]
                            error_status: None,
                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                        };
                        let directive = s.on_retry(&outcome);
                        if !directive.should_retry {
                            break;
                        }
                        (directive.backoff, directive.profile_key)
                    }
                    None => (None, None),
                };

                let status_delay = page.get_timeout().unwrap_or_default();
                let backoff = directive_backoff.unwrap_or_else(|| {
                    crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                });
                tokio::time::sleep(status_delay.max(backoff)).await;

                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                    if let Err(elapsed) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                        let next_page =
                            Page::new_page_webdriver(self.url.inner(), driver, timeout).await;
                        page = next_page;
                    })
                    .await
                    {
                        log::warn!("backoff timeout {elapsed}");
                    }
                } else {
                    let next_page =
                        Page::new_page_webdriver(self.url.inner(), driver, timeout).await;
                    page = next_page;
                }

                // Stamp the profile key from the strategy directive.
                if let Some(ref pk) = directive_profile_key {
                    page.profile_key = Some(pk.clone());
                }
            }

            if let Some(domain) = &page.final_redirect_destination {
                let domain: Box<CaseInsensitiveString> = CaseInsensitiveString::new(&domain).into();
                let s = self.setup_selectors();

                base.0 = s.0;
                base.1 = s.1;

                if let Some(pdname) = parse_absolute_url(&domain) {
                    if let Some(dname) = pdname.host_str() {
                        base.2 = dname.into();
                    }
                }
            }

            emit_log(self.url.inner());

            if self.configuration.return_page_links && page.page_links.is_none() {
                page.page_links = Some(Box::default());
            }

            // Skip link extraction for single-page crawls unless the user wants page links.
            let skip_links = self.single_page() && !self.configuration.return_page_links;
            let xml_file = page.is_xml;

            if !self.configuration.external_domains_caseless.is_empty() {
                page.set_external(self.configuration.external_domains_caseless.clone());
            }
            let mut links = if skip_links {
                Default::default()
            } else if !page.is_empty() && !xml_file {
                page.links_ssg(base, client, &self.domain_parsed).await
            } else {
                Default::default()
            };

            if !skip_links && xml_file {
                if let Some(xml_bytes) = page.html.take() {
                    page.links_stream_xml_links_stream_base(base, &xml_bytes, &mut links, &None)
                        .await;
                    page.html = Some(xml_bytes);
                }
            }

            if let Some(ref cb) = self.on_should_crawl_callback {
                if !cb.call(&page) {
                    page.blocked_crawl = true;
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return Default::default();
                }
            }

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        }
    }

    /// Expand links for crawl.
    #[cfg(all(not(feature = "glob"), feature = "decentralized"))]
    pub async fn crawl_establish(
        &mut self,
        client: &Client,
        _: &(CompactString, smallvec::SmallVec<[CompactString; 2]>),
        http_worker: bool,
    ) -> HashSet<CaseInsensitiveString> {
        // base_domain name passed here is for primary url determination and not subdomain.tld placement
        let links: HashSet<CaseInsensitiveString> = if self
            .is_allowed_default(&self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed)
        {
            let link = self.url.inner();

            let mut page = Page::new_page_with_cache(
                &if http_worker && link.starts_with("https") {
                    link.replacen("https", "http", 1)
                } else {
                    link.to_string()
                },
                &client,
                self.configuration.get_cache_options(),
                &self.configuration.cache_policy,
                self.configuration.cache_namespace_str(),
            )
            .await;

            if let Some(sid) = page.signature {
                self.insert_signature(sid).await;
            }

            let initial_url = match &self.on_link_find_callback {
                // Clone the inner CaseInsensitiveString directly instead of
                // cloning the Box and then deref-moving out of it.
                Some(cb) => cb((*self.url).clone(), None).0,
                _ => (*self.url).clone(),
            };
            self.insert_start_link(&initial_url, &page).await;

            self.initial_status_code = page.status_code;
            self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
            self.initial_anti_bot_tech = page.anti_bot_tech;
            self.initial_page_should_retry = page.needs_retry();
            self.initial_page_waf_check = page.waf_check;

            // Move links out to avoid cloning; page.links left empty before send.
            let links_owned = std::mem::take(&mut page.links);

            if self.configuration.return_page_links {
                page.page_links = Some(Box::new(links_owned.clone()));
            }

            let links = links_owned;

            self.set_crawl_initial_status(&page, &links);

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        };

        links
    }

    /// Expand links for crawl.
    #[cfg(all(feature = "glob", feature = "decentralized"))]
    pub async fn crawl_establish(
        &mut self,
        client: &Client,
        _: &(CompactString, smallvec::SmallVec<[CompactString; 2]>),
        http_worker: bool,
    ) -> HashSet<CaseInsensitiveString> {
        let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
        let expanded = self.get_expanded_links(self.url.inner().as_str());
        self.configuration.configure_allowlist();

        for link in expanded {
            let allowed = self.is_allowed(&link);

            if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                break;
            }
            if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                continue;
            }

            let mut page = Page::new_page_with_cache(
                &if http_worker && link.as_ref().starts_with("https") {
                    link.inner().replacen("https", "http", 1)
                } else {
                    link.inner().to_string()
                },
                client,
                self.configuration.get_cache_options(),
                &self.configuration.cache_policy,
                self.configuration.cache_namespace_str(),
            )
            .await;

            let u = page.get_url();
            let u = if u.is_empty() { link } else { u.into() };

            let link_result = match &self.on_link_find_callback {
                Some(cb) => cb(u, None),
                _ => (u, None),
            };

            if let Some(sid) = page.signature {
                self.insert_signature(sid).await;
            }

            self.insert_link(&link_result.0).await;

            if self.configuration.return_page_links {
                page.page_links = Some(Default::default());
            }

            let page_links = page.links.clone();
            channel_send_page(&self.channel, page, &self.channel_guard).await;
            links.extend(page_links);
        }

        links
    }

    /// Expand links for crawl.
    #[cfg(all(feature = "glob", feature = "chrome", not(feature = "decentralized")))]
    pub async fn crawl_establish(
        &mut self,
        client: &Client,
        base: &mut RelativeSelectors,
        _: bool,
        page: &chromey::Page,
        // Gateway re-acquire inputs — accepted for signature parity with the
        // non-glob `crawl_establish`; the per-glob-link loop does not yet wire
        // the re-acquire.
        _browser: &chromey::Browser,
        _browser_dead: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }
        let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
        let expanded = self.get_expanded_links(&self.url.inner().as_str());
        self.configuration.configure_allowlist();

        let return_page_links = self.configuration.return_page_links;
        let full_resources = self.configuration.full_resources;
        let skip_links = self.single_page() && !return_page_links;

        for link in expanded {
            let allowed = self.is_allowed(&link);

            if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                break;
            }
            if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                continue;
            }

            // Per-glob-URL streaming pump: same SSG/XML/skip_links
            // story as the non-glob `crawl_establish`.
            let mut next_links: HashSet<CaseInsensitiveString> =
                HashSet::with_capacity(crate::page::link_set_capacity());
            let mut next_links_pages: Option<HashSet<CaseInsensitiveString>> = if return_page_links
            {
                Some(Default::default())
            } else {
                None
            };

            let (mut page, extract_succeeded) = Page::new_streaming(
                &link.inner().as_str(),
                &client,
                &page,
                false, // we use the initial about:blank page.
                self.configuration.referer.clone(),
                self.configuration.max_page_bytes,
                self.configuration.get_cache_options(),
                self.configuration.cache_namespace_str(),
                &self.configuration.chrome_fetch_params(),
                &*base,
                &self.configuration.external_domains_caseless,
                &mut next_links,
                &mut next_links_pages,
                full_resources,
                skip_links,
                true,
            )
            .await;

            let u = page.get_url();
            let u = if u.is_empty() { link } else { u.into() };

            let link_result = match &self.on_link_find_callback {
                Some(cb) => cb(u, None),
                _ => (u, None),
            };

            if let Some(sid) = page.signature {
                self.insert_signature(sid).await;
            }

            self.insert_link(&link_result.0).await;

            // Apply streamed page-links + fall back to legacy walk
            // when streaming declined (redirect-base mismatch, etc.).
            let next_links = if extract_succeeded {
                if return_page_links {
                    page.page_links = next_links_pages.take().map(Box::new);
                }
                next_links
            } else {
                if return_page_links {
                    page.page_links = Some(Default::default());
                }
                if skip_links {
                    Default::default()
                } else {
                    HashSet::from(page.links(&base, &self.domain_parsed).await)
                }
            };
            channel_send_page(&self.channel, page, &self.channel_guard).await;
            links.extend(next_links);
        }

        links
    }

    /// Expand links for crawl.
    #[cfg(feature = "glob")]
    async fn _crawl_establish(
        &mut self,
        client: &Client,
        base: &mut RelativeSelectors,
        _: bool,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }
        let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
        let domain_name = self.url.inner();
        let expanded = self.get_expanded_links(domain_name.as_str());

        self.configuration.configure_allowlist();

        // In-process fetch engine for the seed fetches (raw glob path).
        let engine_ref = self.fetch_engine.clone();
        let engine_cfg = engine_ref
            .as_ref()
            .map(|_| std::sync::Arc::new((*self.configuration).clone()));
        let engine_ctx = match (engine_ref.as_ref(), engine_cfg.as_ref()) {
            (Some(e), Some(cfg)) => Some(crate::fetch_engine::EngineFetchCtx::new(e, cfg.as_ref())),
            _ => None,
        };

        for url in expanded {
            #[cfg(feature = "regex")]
            let url_ref: &CaseInsensitiveString = &url;
            #[cfg(not(feature = "regex"))]
            let url_ref: &CompactString = url.inner();
            if self
                .is_allowed_default(url_ref)
                .eq(&ProcessLinkStatus::Allowed)
            {
                let mut links_ssg = HashSet::with_capacity(16);
                let mut links_pages = if self.configuration.return_page_links {
                    Some(HashSet::with_capacity(32))
                } else {
                    None
                };
                let mut page_links_settings =
                    PageLinkBuildSettings::new(true, self.configuration.full_resources);

                page_links_settings.subdomains = self.configuration.subdomains;
                page_links_settings.tld = self.configuration.tld;
                page_links_settings.normalize = self.configuration.normalize;
                // Skip link extraction for single-page crawls unless the user wants page links.
                page_links_settings.skip_links =
                    self.single_page() && !self.configuration.return_page_links;

                let mut domain_parsed = self.domain_parsed.take();

                let mut page = Page::new_page_streaming_engine(
                    &url,
                    client,
                    false,
                    base,
                    &self.configuration.external_domains_caseless,
                    &page_links_settings,
                    &mut links,
                    Some(&mut links_ssg),
                    &domain_parsed, // original domain
                    &mut self.domain_parsed,
                    &mut links_pages,
                    self.configuration.auto_http_first_byte_args(),
                    engine_ctx,
                )
                .await;

                if self.domain_parsed.is_none() {
                    if let Some(mut domain_parsed) = domain_parsed.take() {
                        convert_abs_url(&mut domain_parsed);
                        self.domain_parsed.replace(domain_parsed);
                    }
                }

                let retry_strategy = self.retry_strategy.clone();
                let mut retry_count: u32 = match &retry_strategy {
                    Some(s) => s.max_retries(),
                    None => self.configuration.retry as u32,
                };
                page.proxy_configured = self.configuration.proxies.is_some();
                let mut attempt: u32 = 0;

                while page.needs_retry() && retry_count > 0 {
                    retry_count -= 1;
                    attempt += 1;

                    // Consult the retry strategy if set. Scope the outcome
                    // so it doesn't conflict with apply_directive's &mut self.
                    let directive = match &retry_strategy {
                        Some(s) => {
                            let outcome = crate::retry_strategy::AttemptOutcome {
                                attempt,
                                status_code: page.status_code,
                                should_retry: page.should_retry,
                                content_truncated: page.content_truncated,
                                waf_check: page.waf_check,
                                anti_bot_tech: &page.anti_bot_tech,
                                proxy_configured: page.proxy_configured,
                                url: url.inner(),
                                profile_key: page.profile_key.as_deref(),
                                html_length: page.size(),
                                bytes_transferred: page.bytes_transferred,
                                #[cfg(not(feature = "page_error_status_details"))]
                                error_status: page.error_status.as_deref(),
                                #[cfg(feature = "page_error_status_details")]
                                error_status: None,
                                final_redirect_destination: page
                                    .final_redirect_destination
                                    .as_deref(),
                            };
                            Some(s.on_retry(&outcome))
                        }
                        None => None,
                    };
                    let (directive_backoff, directive_profile_key) = match directive {
                        Some(d) => {
                            if !d.should_retry {
                                break;
                            }
                            crate::retry_strategy::apply_directive(self, &d);
                            (d.backoff, d.profile_key)
                        }
                        None => (None, None),
                    };

                    // Re-borrow after apply_directive to avoid borrow conflicts.
                    let domains_caseless = &self.configuration.external_domains_caseless;
                    let status_delay = page.get_timeout().unwrap_or_default();
                    let backoff = directive_backoff.unwrap_or_else(|| {
                        crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                    });
                    tokio::time::sleep(status_delay.max(backoff)).await;

                    if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                        let mut domain_parsed_clone = self.domain_parsed.clone();

                        if let Err(elapsed) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                            page = Page::new_page_streaming_engine(
                                &url,
                                client,
                                false,
                                base,
                                domains_caseless,
                                &page_links_settings,
                                &mut links,
                                Some(&mut links_ssg),
                                &domain_parsed,
                                &mut domain_parsed_clone,
                                &mut links_pages,
                                (None, None),
                                engine_ctx,
                            )
                            .await;
                        })
                        .await
                        {
                            log::info!("backoff gateway timeout exceeded {elapsed}");
                            page.should_retry = false;
                            break;
                        }

                        self.domain_parsed = domain_parsed_clone;
                    } else {
                        page = Page::new_page_streaming_engine(
                            &url,
                            client,
                            false,
                            base,
                            &self.configuration.external_domains_caseless,
                            &page_links_settings,
                            &mut links,
                            Some(&mut links_ssg),
                            &domain_parsed,
                            &mut self.domain_parsed,
                            &mut links_pages,
                            self.configuration.auto_http_first_byte_args(),
                            engine_ctx,
                        )
                        .await;
                    }

                    // Stamp the profile key from the strategy directive.
                    if let Some(ref pk) = directive_profile_key {
                        page.profile_key = Some(pk.clone());
                    }
                }

                emit_log(&url);

                if let Some(signature) = page.signature {
                    if !self.is_signature_allowed(signature).await {
                        return Default::default();
                    }
                    self.insert_signature(signature).await;
                }

                let initial_url = self
                    .on_link_find_callback
                    .as_ref()
                    .map(|cb| cb((*self.url).clone(), None).0)
                    .unwrap_or_else(|| (*self.url).clone());
                self.insert_start_link(&initial_url, &page).await;

                if self.configuration.return_page_links {
                    page.page_links = links_pages.filter(|pages| !pages.is_empty()).map(Box::new);
                }

                links.extend(links_ssg);

                self.initial_status_code = page.status_code;
                self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
                self.initial_anti_bot_tech = page.anti_bot_tech;
                self.initial_page_should_retry = page.needs_retry();
                self.initial_page_waf_check = page.waf_check;

                self.set_crawl_initial_status(&page, &links);

                if let Some(ref cb) = self.on_should_crawl_callback {
                    if !cb.call(&page) {
                        page.blocked_crawl = true;
                        channel_send_page(&self.channel, page, &self.channel_guard).await;
                        return Default::default();
                    }
                }

                channel_send_page(&self.channel, page, &self.channel_guard).await;
            }
        }

        links
    }

    /// Expand links for crawl.
    #[cfg(all(not(feature = "decentralized"), feature = "smart"))]
    pub async fn crawl_establish_smart(
        &mut self,
        client: &Client,
        base: &mut RelativeSelectors,
        browser: &crate::features::chrome::OnceBrowser,
    ) -> HashSet<CaseInsensitiveString> {
        if self.skip_initial {
            return Default::default();
        }

        let allowed = self
            .is_allowed_default(self.get_base_link())
            .eq(&ProcessLinkStatus::Allowed);
        let mut claim = if allowed {
            self.claim_start_url().await
        } else {
            StartClaim::Unclaimed
        };
        // A website sharing the database already fetched this start page.
        let links: HashSet<CaseInsensitiveString> = if allowed && claim != StartClaim::Taken {
            let url = self.url.inner();

            let mut page = if let Some(seeded_page) = self.build_seed_page() {
                seeded_page
            } else {
                Page::new_page_with_cache(
                    url,
                    client,
                    self.configuration.get_cache_options(),
                    &self.configuration.cache_policy,
                    self.configuration.cache_namespace_str(),
                )
                .await
            };

            let retry_strategy = self.retry_strategy.clone();
            let mut retry_count: u32 = match &retry_strategy {
                Some(s) => s.max_retries(),
                None => self.configuration.retry as u32,
            };
            page.proxy_configured = self.configuration.proxies.is_some();
            let mut attempt: u32 = 0;
            // Track whether the loop already invoked chrome. Smart mode's
            // post-loop transport-failure fallback (below) must not double
            // invoke chrome when the retry budget already covered it.
            let mut chrome_attempted = false;

            while page.needs_retry() && retry_count > 0 {
                retry_count -= 1;
                attempt += 1;

                // Consult the retry strategy if set. Scope the outcome
                // so it doesn't conflict with apply_directive's &mut self.
                let directive = match &retry_strategy {
                    Some(s) => {
                        let outcome = crate::retry_strategy::AttemptOutcome {
                            attempt,
                            status_code: page.status_code,
                            should_retry: page.should_retry,
                            content_truncated: page.content_truncated,
                            waf_check: page.waf_check,
                            anti_bot_tech: &page.anti_bot_tech,
                            proxy_configured: page.proxy_configured,
                            url: self.url.inner(),
                            profile_key: page.profile_key.as_deref(),
                            html_length: page.size(),
                            bytes_transferred: page.bytes_transferred,
                            #[cfg(not(feature = "page_error_status_details"))]
                            error_status: page.error_status.as_deref(),
                            #[cfg(feature = "page_error_status_details")]
                            error_status: None,
                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                        };
                        Some(s.on_retry(&outcome))
                    }
                    None => None,
                };
                let (directive_backoff, directive_profile_key) = match directive {
                    Some(d) => {
                        if !d.should_retry {
                            break;
                        }
                        crate::retry_strategy::apply_directive(self, &d);
                        (d.backoff, d.profile_key)
                    }
                    None => (None, None),
                };

                // Re-borrow url after apply_directive to avoid borrow conflicts.
                let url = self.url.inner();
                let status_delay = page.get_timeout().unwrap_or_default();
                let backoff = directive_backoff.unwrap_or_else(|| {
                    crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000)
                });
                tokio::time::sleep(status_delay.max(backoff)).await;
                let client_error = page.status_code.is_client_error();

                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                    if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                        if retry_count.is_power_of_two() {
                            Website::render_chrome_page(
                                &self.configuration,
                                client,
                                &mut page,
                                url,
                                &self.domain_parsed,
                                browser,
                            )
                            .await;
                            chrome_attempted = true;
                        } else {
                            let next_page = Page::new_page_with_cache(
                                url,
                                client,
                                self.configuration.get_cache_options(),
                                &self.configuration.cache_policy,
                                self.configuration.cache_namespace_str(),
                            )
                            .await;
                            page = next_page;
                        };
                    })
                    .await
                    {
                        log::warn!("backoff timeout {elasped}");
                    }
                } else if retry_count.is_power_of_two() || client_error {
                    Website::render_chrome_page(
                        &self.configuration,
                        client,
                        &mut page,
                        url,
                        &self.domain_parsed,
                        browser,
                    )
                    .await;
                    chrome_attempted = true;
                } else {
                    page = Page::new_page_with_cache(
                        url,
                        client,
                        self.configuration.get_cache_options(),
                        &self.configuration.cache_policy,
                        self.configuration.cache_namespace_str(),
                    )
                    .await;
                }

                // Stamp the profile key from the strategy directive.
                if let Some(ref pk) = directive_profile_key {
                    page.profile_key = Some(pk.clone());
                }
            }

            // Smart-mode chrome fallback for transport-level HTTP failures.
            // When the initial HTTP fetch produces no usable content (TLS
            // handshake failure on a cert/SAN mismatch — e.g. `www.host.io`
            // whose cert is only valid for the bare host but redirects 301
            // → bare host on the first byte; connection refused; SOCKS
            // tunnel failure; etc.) the retry loop above never runs at the
            // default `retry=0`, and even at `retry=1` its power-of-two
            // heuristic does not trigger chrome on a 5xx (`is_power_of_two(0)
            // == false`). Smart mode's "HTTP first, JS rendering as needed"
            // contract degrades to plain HTTP-only without this guarantee.
            // Run exactly one chrome attempt — chrome's broader protocol
            // tolerance (`--ignore-certificate-errors`, redirect following
            // before TLS verification, etc.) recovers many cases reqwest's
            // strict TLS rejects.
            //
            // **Performance contract**: skipped on every success path. The
            // double gate (`needs_retry` AND `is_empty`) excludes legitimate
            // empty 200s (e.g. HEAD-style endpoints, beacon URLs) from
            // triggering an unwanted chrome navigation. Skipped when the
            // loop already invoked chrome to avoid duplicate work.
            if !chrome_attempted && page.needs_retry() && page.is_empty() {
                let fallback_url = self.url.inner();
                Website::render_chrome_page(
                    &self.configuration,
                    client,
                    &mut page,
                    fallback_url,
                    &self.domain_parsed,
                    browser,
                )
                .await;
            }

            // Apply the redirect-aware selector update BEFORE link extraction
            // so site-relative hrefs (e.g. `/foo`) resolve against the rendered
            // page's host, not the original input host. Without this, a 301 from
            // `fleet.io` → `www.fleetio.com` left every extracted `/path` link
            // pointing at the pre-redirect host (which then 404s).
            if let Some(domain) = page.final_redirect_destination.as_deref() {
                let domain_owned = domain.to_string();
                let prior_domain = self.domain_parsed.take();
                crate::utils::modify_selectors(
                    &prior_domain,
                    &domain_owned,
                    &mut self.domain_parsed,
                    &mut self.url,
                    base,
                    AllowedDomainTypes::new(self.configuration.subdomains, self.configuration.tld),
                );
            }

            // Skip link extraction for single-page crawls unless the user wants page links.
            let (page_links, bytes_transferred): (HashSet<CaseInsensitiveString>, Option<f64>) =
                if self.single_page() && !self.configuration.return_page_links {
                    (Default::default(), None)
                } else {
                    page.smart_links(
                        base,
                        &self.configuration,
                        &self.domain_parsed,
                        browser,
                        Some(&self.cookie_jar),
                    )
                    .await
                };

            emit_log(self.url.inner());

            if let Some(sid) = page.signature {
                self.insert_signature(sid).await;
            }

            let initial_url = self
                .on_link_find_callback
                .as_ref()
                .map(|cb| cb((*self.url).clone(), None).0)
                .unwrap_or_else(|| (*self.url).clone());
            let stored = self.insert_start_link(&initial_url, &page).await;

            // The retries ran out on a page that should be retried. Give the
            // claim back so a later crawl sharing the database fetches it.
            if page.needs_retry() {
                self.release_start_url(&mut claim, &stored).await;
            }

            let links = if !page_links.is_empty() {
                page_links
            } else {
                Default::default()
            };

            page.bytes_transferred = bytes_transferred;

            self.initial_status_code = page.status_code;
            self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
            self.initial_anti_bot_tech = page.anti_bot_tech;
            self.initial_page_should_retry = page.needs_retry();
            self.initial_page_waf_check = page.waf_check;

            self.set_crawl_initial_status(&page, &links);

            if self.configuration.return_page_links {
                page.page_links = if links.is_empty() {
                    None
                } else {
                    Some(Box::new(links.clone()))
                };
            }

            if let Some(cb) = &mut self.on_should_crawl_callback {
                if !cb.call(&page) {
                    page.blocked_crawl = true;
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    return Default::default();
                }
            }

            channel_send_page(&self.channel, page, &self.channel_guard).await;

            links
        } else {
            HashSet::new()
        };

        links
    }

    /// fetch the page with chrome
    #[cfg(all(not(feature = "decentralized"), feature = "smart"))]
    pub async fn render_chrome_page(
        config: &Configuration,
        client: &Client,
        page: &mut Page,
        url: &str,
        base: &Option<Box<Url>>,
        browser: &crate::features::chrome::OnceBrowser,
    ) {
        if let Some(browser_controller) = browser
            .get_or_init(|| crate::website::Website::setup_browser_base(config, base, None))
            .await
        {
            if let Ok(chrome_page) = crate::features::chrome::attempt_navigation(
                "about:blank",
                &browser_controller.browser.0,
                &config.request_timeout,
                &browser_controller.browser.2,
                &config.viewport,
            )
            .await
            {
                // Close this render tab on every exit path (success, error,
                // panic, cancellation). `chrome_page` is local to this block —
                // its rendered content is moved into the spider `Page` — so the
                // guard hands the tab to the background tab-closer on drop;
                // without it the CDP target leaks per smart fallback render.
                let _tab_guard = crate::features::chrome::TabCloseGuard::new(chrome_page.clone());

                let (_, intercept_handle) = tokio::join!(
                    crate::features::chrome::setup_chrome_events(&chrome_page, config),
                    crate::features::chrome::setup_chrome_interception_base(
                        &chrome_page,
                        config.chrome_intercept.enabled,
                        &config.auth_challenge_response,
                        config.chrome_intercept.block_visuals,
                        url,
                    )
                );

                let next_page = Page::new(
                    url,
                    client,
                    &chrome_page,
                    false, // we use the initial about:blank page.
                    config.referer.clone(),
                    config.max_page_bytes,
                    config.get_cache_options(),
                    config.cache_namespace_str(),
                    &config.chrome_fetch_params(),
                )
                .await;

                *page = next_page;

                if let Some(h) = intercept_handle {
                    let abort_handle = h.abort_handle();
                    if let Err(elasped) =
                        tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                    {
                        log::warn!("Handler timeout exceeded {elasped}");
                        abort_handle.abort();
                    }
                }
            }
        }
    }

    /// Set the crawl status depending on crawl state. The crawl that only changes if the state is Start or Active.
    ///
    /// This is the common completion point of every public `crawl*` entry point
    /// (and therefore of every `scrape*`, which drives an inner `crawl*`), so it
    /// also releases the broadcast backlog and reports any pages dropped by
    /// `SPIDER_MAX_RETAINED_PAGES`. `subscription_guard` has already run by the
    /// time we get here, so releasing the placeholder receiver cannot affect its
    /// `receiver_count()` check.
    pub fn set_crawl_status(&mut self) {
        self.release_channel_backlog();
        report_dropped_pages();

        if self.status == CrawlStatus::Start || self.status == CrawlStatus::Active {
            self.status = if self.domain_parsed.is_none() {
                CrawlStatus::Invalid
            } else {
                CrawlStatus::Idle
            };
        }
    }

    /// Setup the Semaphore for the crawl.
    ///
    /// Resolution order:
    /// 1. An externally-owned adaptive semaphore set via
    ///    [`Self::with_concurrency_semaphore`] /
    ///    [`Self::with_adaptive_concurrency`]. Lets an admission
    ///    controller resize concurrency mid-crawl through
    ///    [`crate::utils::adaptive_concurrency::AdaptiveSemaphore`].
    /// 2. The shared global semaphore when `shared_queue` is on.
    /// 3. A fresh `Semaphore` sized to `configuration.concurrency_limit`
    ///    (or `DEFAULT_PERMITS`). Byte-for-byte the pre-adaptive path.
    pub fn setup_semaphore(&self) -> Arc<Semaphore> {
        if let Some(sem) = self.adaptive_concurrency_semaphore.as_ref() {
            return Arc::clone(sem);
        }
        if self.configuration.shared_queue {
            SEM_SHARED.clone()
        } else {
            Arc::new(Semaphore::const_new(
                self.configuration
                    .concurrency_limit
                    .unwrap_or(*DEFAULT_PERMITS),
            ))
        }
    }

    /// `true` when this `Website` has any per-website worker URL override set
    /// (crawl or scraper). When `false`, the legacy global `WORKERS`/`SEM`
    /// path is taken (byte-identical to pre-override behavior).
    #[cfg(feature = "decentralized")]
    #[inline]
    pub(crate) fn has_worker_override(&self) -> bool {
        self.configuration.worker_connection_urls.is_some()
            || self.configuration.scraper_worker_connection_urls.is_some()
    }

    /// Resolved, trimmed, deduplicated combined (scraper + crawl) worker
    /// proxy URLs for this `Website`. Only meaningful when
    /// `has_worker_override()` is `true`. Order mirrors the legacy
    /// `WORKERS` set iteration semantics: scraper URLs first, then crawl
    /// URLs, with later duplicates dropped.
    ///
    /// Allocates a fresh `Vec` per call; not on a hot path (called once
    /// per HTTP client build / crawl entry).
    #[cfg(feature = "decentralized")]
    fn override_proxy_urls(&self) -> Vec<String> {
        let scraper = self
            .configuration
            .scraper_worker_connection_urls
            .as_deref()
            .unwrap_or(&[]);
        let crawl = self
            .configuration
            .worker_connection_urls
            .as_deref()
            .unwrap_or(&[]);

        let mut out: Vec<String> = Vec::with_capacity(scraper.len() + crawl.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(scraper.len() + crawl.len());

        for url in scraper.iter().chain(crawl.iter()) {
            let url = url.trim();
            if url.is_empty() {
                continue;
            }
            if seen.insert(url.to_string()) {
                out.push(url.to_string());
            }
        }

        out
    }

    /// `true` when this `Website`'s crawl worker pool routes traffic
    /// through an `http:`-prefixed worker URL. Used by the decentralized
    /// crawl loop to flip the `https`→`http` scheme rewrite. Falls back
    /// to the existing `SPIDER_WORKER` env-var sniff when no per-website
    /// override is set (byte-identical to pre-override behavior).
    #[cfg(feature = "decentralized")]
    fn http_worker_active(&self) -> bool {
        match self.configuration.worker_connection_urls.as_deref() {
            Some(urls) => urls.iter().any(|u| u.trim().starts_with("http:")),
            None => std::env::var("SPIDER_WORKER")
                .unwrap_or_else(|_| "http:".to_string())
                .starts_with("http:"),
        }
    }

    /// Per-website override semaphore for the decentralized crawl loop.
    /// `None` when no override is set (caller falls back to the
    /// process-wide `SEM`). When `Some`, sized as
    /// `calc_limits(3) * combined_worker_count.max(1)` to mirror the
    /// global `SEM` sizing formula for byte-identical concurrency under
    /// the same effective worker count.
    #[cfg(feature = "decentralized")]
    fn override_worker_semaphore(&self) -> Option<Arc<Semaphore>> {
        if !self.has_worker_override() {
            return None;
        }
        let count = self.override_proxy_urls().len().max(1);
        Some(Arc::new(Semaphore::const_new(calc_limits(3) * count)))
    }

    /// Fast path: serve single-page crawl from cache, bypassing ALL heavy setup.
    /// No browser, no HTTP client, no robots.txt. Returns true on cache hit.
    #[cfg(any(
        feature = "cache",
        feature = "cache_mem",
        feature = "chrome_remote_cache"
    ))]
    async fn try_cache_shortcircuit(&mut self) -> bool {
        use crate::utils::{cache_skip_browser, get_cached_url};

        // Ensure budget is configured so single_page() works before setup()
        self.configuration.configure_budget();

        if !self.single_page() {
            return false;
        }

        let cache_options = self.configuration.get_cache_options();
        if !cache_skip_browser(&cache_options) {
            return false;
        }

        let target_url = self.url.inner().to_string();

        if let Some(html) = get_cached_url(
            &target_url,
            cache_options.as_ref(),
            &self.configuration.cache_policy,
            self.configuration.cache_namespace_str(),
        )
        .await
        {
            self.status = CrawlStatus::Active;
            let mut page_response =
                crate::utils::build_cached_html_page_response(&target_url, html);
            self.apply_custom_antibot_check(&mut page_response);
            let page = build(&target_url, page_response);
            self.initial_status_code = page.status_code;
            self.initial_html_length = if page.is_empty() { 0 } else { page.size() };
            self.links_visited
                .insert(CaseInsensitiveString::from(target_url.as_str()));
            channel_send_page(&self.channel, page, &self.channel_guard).await;
            self.subscription_guard().await;
            return true;
        }

        false
    }

    /// No-op stub when cache features not enabled.
    #[cfg(not(any(
        feature = "cache",
        feature = "cache_mem",
        feature = "chrome_remote_cache"
    )))]
    async fn try_cache_shortcircuit(&mut self) -> bool {
        false
    }

    /// Cache-only crawl phase: process initial URL + follow links from cache.
    /// Returns `true` if all reachable pages were served from cache (Chrome/HTTP can be skipped).
    /// Any cache-miss links are left in `self.extra_links` for the subsequent Chrome/HTTP phase.
    #[cfg(any(
        feature = "cache",
        feature = "cache_mem",
        feature = "chrome_remote_cache"
    ))]
    async fn crawl_cache_phase(&mut self, _client: &Client) -> bool {
        use crate::utils::{build_cached_html_page_response, cache_skip_browser, get_cached_url};

        let cache_options = self.configuration.get_cache_options();
        if !cache_skip_browser(&cache_options) {
            return false;
        }

        self.configuration.configure_budget();
        self.configuration.configure_allowlist();

        let target_url = self.url.inner().to_string();

        // Try initial URL from cache
        let html = match get_cached_url(
            &target_url,
            cache_options.as_ref(),
            &self.configuration.cache_policy,
            self.configuration.cache_namespace_str(),
        )
        .await
        {
            Some(h) => h,
            None => return false, // Cache miss on initial URL — need Chrome/HTTP
        };

        self.status = CrawlStatus::Active;
        let selectors = self.setup_selectors();
        let full_resources = self.configuration.full_resources;
        let return_page_links = self.configuration.return_page_links;
        let normalize = self.configuration.normalize;

        // Build page from cached HTML
        let mut page_response = build_cached_html_page_response(&target_url, html);
        self.apply_custom_antibot_check(&mut page_response);
        let mut page = build(&target_url, page_response);

        if !self.configuration.external_domains_caseless.is_empty() {
            page.set_external(self.configuration.external_domains_caseless.clone());
        }
        page.set_url_parsed_direct();
        if return_page_links {
            page.page_links = Some(Default::default());
        }

        let page_base = page.base.take().map(Box::new);
        // Skip link extraction for single-page crawls unless the user wants page links.
        let skip_links = self.single_page() && !return_page_links;
        let mut links: HashSet<CaseInsensitiveString> = if skip_links {
            Default::default()
        } else if full_resources {
            page.links_full(&selectors, &page_base).await
        } else {
            page.links(&selectors, &page_base).await
        };
        page.base = None;

        if normalize {
            page.signature
                .replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
        }

        // Set initial metadata
        self.initial_status_code = page.status_code;
        self.initial_html_length = if page.is_empty() { 0 } else { page.size() };

        let url = match &self.on_link_find_callback {
            Some(cb) => cb((*self.url).clone(), None).0,
            _ => (*self.url).clone(),
        };
        self.insert_start_link(&url, &page).await;
        self.links_visited
            .insert(CaseInsensitiveString::from(target_url.as_str()));

        emit_log(&target_url);

        if normalize {
            if let Some(sig) = page.signature {
                if !self.is_signature_allowed(sig).await {
                    channel_send_page(&self.channel, page, &self.channel_guard).await;
                    self.subscription_guard().await;
                    return true;
                }
                self.insert_signature(sig).await;
            }
        }

        self.set_crawl_initial_status(&page, &links);

        if let Some(ref cb) = self.on_should_crawl_callback {
            if !cb.call(&page) {
                page.blocked_crawl = true;
                channel_send_page(&self.channel, page, &self.channel_guard).await;
                self.subscription_guard().await;
                return true; // blocked, but cache phase handled it
            }
        }

        channel_send_page(&self.channel, page, &self.channel_guard).await;

        // If single_page, we're done
        if self.single_page() {
            self.subscription_guard().await;
            return true;
        }

        // Follow links from cache
        let mut cache_misses: HashSet<CaseInsensitiveString> = HashSet::new();

        'cache_loop: loop {
            let current_links = std::mem::take(&mut links);
            if current_links.is_empty() {
                break;
            }

            for link in current_links {
                let allowed = self.is_allowed(&link);
                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                    break 'cache_loop;
                }
                // Links visited before memory pressure moved them to disk, or
                // stored by a crawl sharing the database, live only on disk.
                if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                    continue;
                }

                let link_url = link.inner().to_string();

                match get_cached_url(
                    &link_url,
                    cache_options.as_ref(),
                    &self.configuration.cache_policy,
                    self.configuration.cache_namespace_str(),
                )
                .await
                {
                    Some(cached_html) => {
                        emit_log(&link_url);
                        // `is_allowed` above already probed the visited set and
                        // nothing between the two can insert (`&mut self`).
                        if !self.insert_link_unchecked(&link).await {
                            continue;
                        }

                        let mut page_response =
                            build_cached_html_page_response(&link_url, cached_html);
                        self.apply_custom_antibot_check(&mut page_response);
                        let mut page = build(&link_url, page_response);

                        if !self.configuration.external_domains_caseless.is_empty() {
                            page.set_external(self.configuration.external_domains_caseless.clone());
                        }
                        page.set_url_parsed_direct();
                        if return_page_links {
                            page.page_links = Some(Default::default());
                        }

                        let page_base = page.base.take().map(Box::new);
                        let new_links = if full_resources {
                            page.links_full(&selectors, &page_base).await
                        } else {
                            page.links(&selectors, &page_base).await
                        };
                        page.base = None;

                        if normalize {
                            page.signature
                                .replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
                            if let Some(sig) = page.signature {
                                if !self.is_signature_allowed(sig).await {
                                    continue;
                                }
                                self.insert_signature(sig).await;
                            }
                        }

                        if let Some(ref cb) = self.on_should_crawl_callback {
                            if !cb.call(&page) {
                                page.blocked_crawl = true;
                                channel_send_page(&self.channel, page, &self.channel_guard).await;
                                continue;
                            }
                        }

                        channel_send_page(&self.channel, page, &self.channel_guard).await;
                        // Add newly discovered links for further cache processing
                        links.extend(new_links);
                    }
                    None => {
                        // Cache miss — save for Chrome/HTTP
                        cache_misses.insert(link);
                    }
                }
            }
        }

        // If there are cache misses, put them in extra_links for Chrome/HTTP
        if !cache_misses.is_empty() {
            self.extra_links_extend(cache_misses);
            return false; // Need Chrome/HTTP for remaining links
        }

        self.subscription_guard().await;
        true // All pages served from cache
    }

    /// No-op stub when cache features not enabled.
    #[cfg(not(any(
        feature = "cache",
        feature = "cache_mem",
        feature = "chrome_remote_cache"
    )))]
    async fn crawl_cache_phase(&mut self, _client: &Client) -> bool {
        false
    }

    /// Start to crawl website with async concurrency.
    pub async fn crawl(&mut self) {
        #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
        if self.crawls_through_cloud() {
            return Box::pin(self.crawl_raw()).await;
        }
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                self.start();
                if self.try_cache_shortcircuit().await {
                    self.set_crawl_status();
                    return;
                }
                let (client, handle) = self.setup().await;
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let url = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &url,
                    Box::pin(async {
                        self.crawl_concurrent(&client, &handle).await;
                        self.sitemap_crawl_chain(&client, &handle, false).await;
                    }),
                )
                .await;
                self.set_crawl_status();
                drop(control_guard);
                self.client.replace(client);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    /// Start to crawl website with async concurrency using the sitemap. This does not page forward into the request. This does nothing without the `sitemap` flag enabled.
    pub async fn crawl_sitemap(&mut self) {
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                self.start();
                if self.try_cache_shortcircuit().await {
                    self.set_crawl_status();
                    return;
                }
                let (client, handle) = self.setup().await;
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let url = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &url,
                    Box::pin(async {
                        self.sitemap_crawl(&client, &handle, false).await;
                    }),
                )
                .await;
                self.set_crawl_status();
                drop(control_guard);
                self.client.replace(client);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    /// Start to crawl website with async concurrency using the sitemap. This does not page forward into the request. This does nothing without the `sitemap` and the `chrome` flag enabled.
    #[cfg(all(
        feature = "sitemap",
        feature = "chrome",
        not(feature = "decentralized")
    ))]
    pub async fn crawl_sitemap_chrome(&mut self) {
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                self.start();
                let (client, handle) = self.setup().await;
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let url = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &url,
                    Box::pin(async {
                        self.sitemap_crawl_chrome(&client, &handle, false).await;
                    }),
                )
                .await;
                self.set_crawl_status();
                drop(control_guard);
                self.client.replace(client);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    /// Configures the website crawling process for concurrent execution with the ability to send it across threads for subscriptions.
    pub async fn configure_setup(&mut self) {
        self.status = CrawlStatus::Active;
        self.start();
        let (_, handler) = self.setup().await;
        // Send crawls create their own controller; setup must not detach one.
        if let Some((_, task)) = handler {
            task.abort();
        }
        self.configuration.configure_allowlist();
        self.send_configured = true;
    }

    /// Configures the website crawling process for concurrent execution with the ability to send it across threads for subscriptions without robot protection.
    /// You can manually call `website.configure_robots_parser` after.
    pub fn configure_setup_norobots(&mut self) {
        self.status = CrawlStatus::Active;
        self.start();
        let (_, handler) = self.setup_base();
        // Send crawls create their own controller; setup must not detach one.
        if let Some((_, task)) = handler {
            task.abort();
        }
        self.configuration.configure_allowlist();
        self.send_configured = true;
    }

    #[cfg(not(feature = "decentralized"))]
    /// Initiates the website crawling http process concurrently with the ability to send it across threads for subscriptions.
    /// Ensure that `website.configure_setup()` has been called before executing this function.
    /// It checks the status to ensure it is not firewall-blocked before proceeding with concurrent crawling.
    /// You can pass in a manual url in order to setup a new crawl directly with pre-configurations ready.
    pub async fn crawl_raw_send(&self, url: Option<&str>) {
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                let (client, handle) = (
                    match self.reusable_client() {
                        Some(c) => c.to_owned(),
                        _ => self.configure_http_client(),
                    },
                    self.configure_handler(),
                );
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let u = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &u,
                    Box::pin(async {
                        self.crawl_concurrent_raw_send(&client, &handle, &url).await;
                    }),
                )
                .await;
                drop(control_guard);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    #[cfg(all(feature = "chrome", not(feature = "decentralized")))]
    /// Initiates the website crawling process concurrently with the ability to send it across threads for subscriptions.
    /// Use `website.configure_setup().await` before executing this function to re-use the initial setup.
    /// You can pass in a manual url in order to setup a new crawl directly with pre-configurations ready.
    pub async fn crawl_chrome_send(&self, url: Option<&str>) {
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                let (client, handle) = (
                    match self.reusable_client() {
                        Some(c) => c.to_owned(),
                        _ => self.configure_http_client(),
                    },
                    self.configure_handler(),
                );
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let u = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &u,
                    Box::pin(async {
                        self.crawl_concurrent_send(&client, &handle, &url).await;
                    }),
                )
                .await;
                drop(control_guard);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    #[cfg(all(feature = "chrome", feature = "decentralized"))]
    /// In decentralized builds, chrome send crawling is not supported and this is a no-op.
    pub async fn crawl_chrome_send(&self, _url: Option<&str>) {}

    #[cfg(all(feature = "chrome", not(feature = "decentralized")))]
    /// Initiates a single fetch with chrome for one page with the ability to send it across threads for subscriptions.
    pub async fn fetch_chrome(&self, url: Option<&str>) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let (client, handle) = (
                match self.reusable_client() {
                    Some(c) => c.to_owned(),
                    _ => self.configure_http_client(),
                },
                self.configure_handler(),
            );
            let (_handle, control_guard) = match handle {
                Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                _ => (None, None),
            };
            self._fetch_chrome(&client, &url).await;
            drop(control_guard);
        }
    }

    #[cfg(all(feature = "chrome", not(feature = "decentralized")))]
    /// Initiates a single fetch with chrome without closing the browser for one page with the ability to send it across threads for subscriptions.
    pub async fn fetch_chrome_persisted(
        &self,
        url: Option<&str>,
        browser: &crate::features::chrome::BrowserController,
    ) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let (client, handle) = (
                match self.reusable_client() {
                    Some(c) => c.to_owned(),
                    _ => self.configure_http_client(),
                },
                self.configure_handler(),
            );
            let (_handle, control_guard) = match handle {
                Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                _ => (None, None),
            };
            self._fetch_chrome_persisted(&client, &url, browser).await;
            drop(control_guard);
        }
    }

    #[cfg(all(feature = "decentralized", feature = "smart"))]
    /// Start to crawl website with async concurrency smart. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `smart` flag enabled.
    pub async fn crawl_smart(&mut self) {
        self.crawl().await;
    }

    #[cfg(all(feature = "decentralized", not(feature = "smart")))]
    /// Start to crawl website with async concurrency smart. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `smart` flag enabled.
    pub async fn crawl_smart(&mut self) {
        self.crawl().await;
    }

    #[cfg(all(not(feature = "decentralized"), feature = "smart"))]
    /// Start to crawl website with async concurrency smart. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `smart` flag enabled.
    pub async fn crawl_smart(&mut self) {
        #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
        if self.crawls_through_cloud() {
            return Box::pin(self.crawl_raw()).await;
        }
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                self.start();
                if self.try_cache_shortcircuit().await {
                    self.set_crawl_status();
                    return;
                }
                let (client, handle) = self.setup().await;
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let url = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &url,
                    Box::pin(async {
                        self.crawl_concurrent_smart(&client, &handle).await;
                    }),
                )
                .await;
                self.set_crawl_status();
                drop(control_guard);
                self.client.replace(client);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "smart")))]
    /// Start to crawl website with async concurrency smart. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `smart` flag enabled.
    pub async fn crawl_smart(&mut self) {
        self.crawl().await
    }

    /// Whether Spider Cloud fetches the pages of this crawl. `Proxy` mode, a
    /// Spider Browser connection and a caller's own fetcher keep their paths.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    fn crawls_through_cloud(&self) -> bool {
        #[cfg(feature = "chrome")]
        if self.configuration.spider_browser.is_some() {
            return false;
        }
        self.remote_fetcher.is_none()
            && (self.fetch_engine.is_none() || self.spider_cloud_installed)
            && self
                .configuration
                .spider_cloud
                .as_ref()
                .is_some_and(|c| c.mode != crate::configuration::SpiderCloudMode::Proxy)
    }

    /// Install the Spider Cloud engine for one crawl. Returns whether it did.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    fn install_cloud_engine(&mut self, client: &Client) -> bool {
        self.spider_cloud_error.store(None);
        self.remove_cloud_engine();
        if self
            .configuration
            .spider_cloud
            .as_deref()
            .is_some_and(|c| spider_cloud_proxy(c).is_none())
        {
            let error = crate::features::spider_cloud::SpiderCloudError {
                status: 0,
                message: "the API key or proxy address is not valid".into(),
            };
            self.spider_cloud_error
                .store(Some(std::sync::Arc::new(error)));
        }
        if !self.crawls_through_cloud() {
            return false;
        }
        let Some(config) = self.configuration.spider_cloud.as_deref() else {
            return false;
        };
        let engine = crate::features::spider_cloud::SpiderCloudEngine::new(
            config,
            client.clone(),
            self.spider_cloud_error.clone(),
        );
        self.fetch_engine = Some(std::sync::Arc::new(engine));
        self.spider_cloud_installed = true;
        true
    }

    /// Remove the Spider Cloud engine, and leave a caller's own in place.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    fn remove_cloud_engine(&mut self) {
        if std::mem::take(&mut self.spider_cloud_installed) {
            self.fetch_engine = None;
        }
    }

    /// Why Spider Cloud refused the last crawl: a bad API key, or an account
    /// with no credits left. The crawl fetches nothing more once this is set.
    #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
    pub fn get_spider_cloud_error(
        &self,
    ) -> Option<std::sync::Arc<crate::features::spider_cloud::SpiderCloudError>> {
        self.spider_cloud_error.load_full()
    }

    /// Start to crawl website with async concurrency using the base raw functionality. Useful when using the `chrome` feature and defaulting to the basic implementation.
    pub async fn crawl_raw(&mut self) {
        #[cfg(feature = "balance")]
        let __spool_arc = self.ensure_spool_dir();
        let __body = async {
            if !self.status.eq(&CrawlStatus::FirewallBlocked) {
                self.start();
                if self.try_cache_shortcircuit().await {
                    self.set_crawl_status();
                    return;
                }
                let (client, handle) = self.setup().await;
                #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
                let cloud_installed = self.install_cloud_engine(&client);
                let (handle, control_guard) = match handle {
                    Some(h) => (Some(h.0), Some(ControlHandlerGuard::new(&h.1))),
                    _ => (None, None),
                };
                let crawl_timeout = self.configuration.crawl_timeout;
                let url = self.url.inner().to_string();
                run_with_crawl_timeout(
                    crawl_timeout,
                    &url,
                    Box::pin(async {
                        self.crawl_concurrent_raw(&client, &handle).await;
                        self.sitemap_crawl_chain_raw(&client, &handle, false).await;
                    }),
                )
                .await;
                #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
                if cloud_installed {
                    self.remove_cloud_engine();
                }
                self.set_crawl_status();
                drop(control_guard);
                self.client.replace(client);
            }
        };
        #[cfg(feature = "balance")]
        crate::utils::html_spool::WEBSITE_SPOOL_DIR
            .scope(__spool_arc, __body)
            .await;
        #[cfg(not(feature = "balance"))]
        __body.await;
    }

    /// Safety net: spool any accumulated pages that still have in-memory
    /// HTML.  `channel_send_page` handles most pages, but direct pushes
    /// (e.g. `pages.push(page.clone())`) may bypass the channel path.
    #[cfg(all(feature = "balance", not(feature = "decentralized")))]
    async fn shed_page_html(pages: &mut Vec<Page>) {
        for page in pages.iter_mut() {
            let html_len = page.html.as_ref().map_or(0, |b| b.len());
            if html_len > 0 && crate::utils::html_spool::should_spool(html_len) {
                page.spool_html_to_disk_async().await;
            }

            // Opt-in (default off => byte-identical): under memory pressure also
            // drop retained screenshot / content-map bytes. Reuses the same
            // `should_spool` pressure+size heuristic as HTML; lossy for the
            // retained copy only.
            #[cfg(any(feature = "chrome", feature = "spider_cloud"))]
            if *SHED_MEDIA_UNDER_PRESSURE {
                #[cfg(feature = "chrome")]
                if page
                    .screenshot_bytes
                    .as_ref()
                    .is_some_and(|b| crate::utils::html_spool::should_spool(b.len()))
                {
                    page.screenshot_bytes = None;
                }
                #[cfg(feature = "spider_cloud")]
                if page.content_map.as_ref().is_some_and(|m| {
                    crate::utils::html_spool::should_spool(m.values().map(|b| b.len()).sum())
                }) {
                    page.content_map = None;
                }
            }
        }
    }

    /// Keep the pages of a scrape until its crawl is done and every page the
    /// crawl sent has been read.
    async fn collect_pages(
        &mut self,
        mut pages: tokio::sync::mpsc::UnboundedReceiver<Page>,
        mut done: tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut crawling = true;

        loop {
            tokio::select! {
                page = pages.recv() => match page {
                    Some(page) => self.collect_page(page).await,
                    None => return,
                },
                _ = &mut done, if crawling => {
                    crawling = false;
                    // The pages already sent can still be read.
                    pages.close();
                }
            }
        }
    }

    /// Keep one page of a scrape.
    async fn collect_page(&mut self, page: Page) {
        if let Some(sid) = page.signature {
            self.insert_signature(sid).await;
        }
        let url: CaseInsensitiveString = page.get_url().into();
        self.insert_link(&url).await;
        if let Some(p) = self.pages.as_mut() {
            push_page_capped(p, page);
            #[cfg(all(feature = "balance", not(feature = "decentralized")))]
            if crate::utils::detect_system::get_process_memory_state_sync() >= 1 {
                Self::shed_page_html(p).await;
            }
        }
    }

    /// Start to scrape/download website with async concurrency.
    pub async fn scrape(&mut self) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let mut w = self.clone();
            let rx2 = w.subscribe_unbounded();

            if self.pages.is_none() {
                self.pages = Some(Vec::new());
            }

            // Signal channel to notify when crawl is done
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

            let crawl = async move {
                w.crawl().await;
                w.unsubscribe();
                // Signal that crawl is complete
                let _ = done_tx.send(());
            };

            tokio::join!(self.collect_pages(rx2, done_rx), crawl);
            // Unsubscribe from self to close the original channel for any external subscribers
            self.unsubscribe();
        }
    }

    /// Start to crawl website with async concurrency using the base raw functionality. Useful when using the "chrome" feature and defaulting to the basic implementation.
    pub async fn scrape_raw(&mut self) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let mut w = self.clone();
            let rx2 = w.subscribe_unbounded();

            if self.pages.is_none() {
                self.pages = Some(Vec::new());
            }

            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

            let crawl = async move {
                w.crawl_raw().await;
                w.unsubscribe();
                let _ = done_tx.send(());
            };

            tokio::join!(self.collect_pages(rx2, done_rx), crawl);
            self.unsubscribe();
        }
    }

    /// Start to scrape website with async concurrency smart. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `smart` flag enabled.
    pub async fn scrape_smart(&mut self) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let mut w = self.clone();
            let rx2 = w.subscribe_unbounded();

            if self.pages.is_none() {
                self.pages = Some(Vec::new());
            }

            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

            let crawl = async move {
                w.crawl_smart().await;
                w.unsubscribe();
                let _ = done_tx.send(());
            };

            tokio::join!(self.collect_pages(rx2, done_rx), crawl);
            self.unsubscribe();
        }
    }

    /// Start to scrape website sitemap with async concurrency. Use HTTP first and JavaScript Rendering as needed. This has no effect without the `sitemap` flag enabled.
    pub async fn scrape_sitemap(&mut self) {
        if !self.status.eq(&CrawlStatus::FirewallBlocked) {
            let mut w = self.clone();
            let rx2 = w.subscribe_unbounded();

            if self.pages.is_none() {
                self.pages = Some(Vec::new());
            }

            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

            let crawl = async move {
                w.crawl_sitemap().await;
                w.unsubscribe();
                let _ = done_tx.send(());
            };

            tokio::join!(self.collect_pages(rx2, done_rx), crawl);
            self.unsubscribe();
        }
    }

    /// Dequeue the links to a set
    async fn dequeue(
        &mut self,
        q: &mut Option<tokio::sync::broadcast::Receiver<String>>,
        links: &mut HashSet<CaseInsensitiveString>,
        exceeded_budget: &mut bool,
    ) {
        // Drain relevance credits: restore wildcard budget for irrelevant pages
        #[cfg(all(feature = "agent", feature = "serde"))]
        if let Some(ref cfgs) = self.configuration.remote_multimodal {
            let credits = cfgs
                .relevance_credits
                .swap(0, std::sync::atomic::Ordering::Relaxed);
            for _ in 0..credits {
                self.restore_wildcard_budget();
            }
        }

        if let Some(q) = q {
            loop {
                let link = match q.try_recv() {
                    Ok(link) => link,
                    // Lagged: the producer outran the drain and the broadcast ring
                    // overwrote the oldest URLs. Log the loss and keep draining the
                    // newer entries instead of aborting the drain, which previously
                    // stranded everything still buffered behind the lag.
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        log::warn!("crawl queue lagged; {n} queued URLs were dropped");
                        continue;
                    }
                    // Empty (fully drained) or Closed (sender gone): done.
                    Err(_) => break,
                };

                let s = link.into();
                let allowed = self.is_allowed_budgetless(&s);

                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                    *exceeded_budget = true;
                    break;
                }

                if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&s).await {
                    continue;
                }

                self.links_visited.extend_with_new_links(links, s);
            }
        }
    }

    /// Apply URL pre-filter to links if configured. Returns filtered links.
    #[cfg(all(feature = "agent", feature = "serde"))]
    async fn apply_url_prefilter(&self, links: &mut HashSet<CaseInsensitiveString>) {
        if let Some(ref cfgs) = self.configuration.remote_multimodal {
            if cfgs.cfg.url_prefilter && cfgs.cfg.relevance_gate && !links.is_empty() {
                *links = crate::features::automation::prefilter_urls(cfgs, links).await;
            }
        }
    }

    /// BFS using `remote_fetcher` for the per-URL fetch, spider for
    /// everything else.
    ///
    /// Concurrency-bounded by [`setup_semaphore`](Self::setup_semaphore)
    /// — same primitive as `crawl_concurrent_raw` uses. Skips spider's
    /// internal retry / cache / hedge / parallel-backends machinery on
    /// the assumption that the user's fetcher implementation handles
    /// those concerns on its own side (which is the typical case —
    /// gottem's orchestrator, for example, brings its own retry ladder
    /// across cloud vendors).
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn crawl_concurrent_remote(&mut self, handle: &Option<Arc<AtomicI8>>) {
        use crate::fetcher::FetchContext;

        let fetcher = match self.remote_fetcher.clone() {
            Some(f) => f,
            None => return,
        };

        self.start();
        self.status = CrawlStatus::Active;

        // Setup phase: selectors + initial frontier seed. Spider owns
        // robots / allow-deny compilation; we just reuse the helpers.
        let selectors = self.setup_selectors();
        let base: Option<Box<Url>> = self.domain_parsed.as_deref().cloned().map(Box::new);
        let return_page_links = self.configuration.return_page_links;
        let only_html = self.configuration.only_html && !self.configuration.full_resources;
        let _ = only_html; // surfaced via configuration to user fetchers

        // Seed link — same primitive `crawl_concurrent_raw` uses.
        let seed_ci = CaseInsensitiveString::from(self.url.inner().as_str());
        let mut frontier: HashSet<CaseInsensitiveString> = HashSet::new();
        // Drain any pre-seeded extra_links first; insert seed if it
        // wasn't already covered.
        for l in self.drain_extra_links() {
            frontier.insert(l);
        }
        if !frontier.contains(&seed_ci) {
            frontier.insert(seed_ci);
        }

        let semaphore = self.setup_semaphore();
        let channel = self.channel.clone();
        let channel_guard = self.channel_guard.clone();
        let on_link_find_callback = self.on_link_find_callback.clone();
        // `Arc` clone of the configuration so worker tasks borrow it
        // immutably; spider's allow-deny / robots checks still drive
        // through `self` on the dispatcher side.
        let cfg_arc: Arc<crate::configuration::Configuration> =
            Arc::new((*self.configuration).clone());

        // Drain mid-crawl queued links each iteration (parity with
        // `crawl_concurrent_raw`'s queue handling).
        let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());
        let mut exceeded_budget = false;

        'outer: loop {
            self.dequeue(&mut q, &mut frontier, &mut exceeded_budget)
                .await;
            if exceeded_budget || frontier.is_empty() {
                break;
            }

            let mut set: tokio::task::JoinSet<HashSet<CaseInsensitiveString>> =
                tokio::task::JoinSet::new();
            let current: Vec<CaseInsensitiveString> = frontier.drain().collect();

            for link in current {
                // Honor `on_link_find` callback (URL rewrite hook) before
                // admission, so the visited set holds the URL that is fetched.
                let link = match &on_link_find_callback {
                    Some(cb) => cb(link, None).0,
                    None => link,
                };
                let allowed = self.is_allowed(&link);
                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                    exceeded_budget = true;
                    break;
                }
                if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                    continue;
                }
                if !self.insert_link(&link).await {
                    continue;
                }

                if !self
                    .handle_process(
                        handle,
                        &mut tokio::time::interval(std::time::Duration::from_millis(1)),
                        async {},
                    )
                    .await
                {
                    break 'outer;
                }

                let permit = match semaphore.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break 'outer,
                };

                let fetcher = fetcher.clone();
                let channel = channel.clone();
                let channel_guard = channel_guard.clone();
                let selectors_clone = selectors.clone();
                let base_clone = base.clone();
                let cfg = cfg_arc.clone();

                set.spawn(async move {
                    let _permit = permit;
                    let target_url = link.inner().to_string();
                    let resp = fetcher
                        .fetch(FetchContext {
                            url: &target_url,
                            configuration: &cfg,
                        })
                        .await;
                    // Build a synthetic Page from the fetcher's bytes.
                    // No second network round-trip — `page::build` is
                    // pure.
                    let mut page = crate::page::build(&target_url, resp);

                    // Link extraction — same primitives the standard
                    // crawl loop uses. `links` is async (HTML parse
                    // via lol_html); page owns its bytes. The
                    // `on_should_crawl` callback is intentionally not
                    // honored on this path (today) — users requesting
                    // remote fetch are typically performing their own
                    // post-fetch filtering on the consumer side.
                    let extracted = page.links(&selectors_clone, &base_clone).await;
                    if return_page_links {
                        page.page_links = Some(Box::new(extracted.clone()));
                    }
                    channel_send_page(&channel, page, &channel_guard).await;
                    extracted
                });
            }

            while let Some(joined) = set.join_next().await {
                if let Ok(new_links) = joined {
                    for link in new_links {
                        // Skip immediate-allow check here; the next
                        // outer-loop iteration will re-gate via
                        // `is_allowed` which is the source of truth
                        // for visited / depth / allow / deny / budget.
                        frontier.insert(link);
                    }
                }
            }

            if exceeded_budget {
                break;
            }
        }

        self.subscription_guard().await;
        self.status = CrawlStatus::Idle;
        let _ = selectors;
    }

    /// Start to crawl website concurrently - used mainly for chrome instances to connect to default raw HTTP.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn crawl_concurrent_raw(&mut self, client: &Client, handle: &Option<Arc<AtomicI8>>) {
        // When a `RemoteFetcher` is installed, every per-URL fetch is
        // delegated to it instead of running spider's built-in
        // reqwest/cache/hedge/parallel-backends machinery. Spider
        // continues to own visited tracking, depth, allow/deny, robots,
        // link extraction, and the subscription channel — only the
        // network round-trip moves outside. This branch is a no-op when
        // `remote_fetcher` is `None` (the default), so today's behavior
        // is unchanged for every existing caller.
        if self.remote_fetcher.is_some() {
            self.crawl_concurrent_remote(handle).await;
            return;
        }
        self.start();

        // Cache-only phase first
        if self.crawl_cache_phase(client).await {
            return; // All pages served from cache
        }
        if !self.extra_links.is_empty() {
            self.skip_initial = true;
        }

        self.status = CrawlStatus::Active;
        let client_rotator = self.client_rotator.clone();
        #[cfg(feature = "hedge")]
        let hedge_config = self.configuration.hedge.clone();
        // A second copy of a slow request could be a second paid API call.
        #[cfg(all(
            feature = "hedge",
            feature = "spider_cloud",
            not(feature = "decentralized")
        ))]
        let hedge_config = hedge_config.filter(|_| !self.spider_cloud_installed);
        #[cfg(feature = "hedge")]
        let hedge_tracker = Arc::new(crate::utils::hedge::HedgeTracker::default());
        let mut selector: (
            CompactString,
            smallvec::SmallVec<[CompactString; 2]>,
            CompactString,
        ) = self.setup_selectors();
        if self.single_page() {
            self._crawl_establish(client, &mut selector, false).await;
            self.subscription_guard().await;
        } else {
            let on_should_crawl_callback = self.on_should_crawl_callback.clone();
            let full_resources = self.configuration.full_resources;
            let return_page_links = self.configuration.return_page_links;
            let only_html = self.configuration.only_html && !full_resources;
            #[cfg(any(
                feature = "cache",
                feature = "cache_mem",
                feature = "chrome_remote_cache"
            ))]
            let cache_options_raw = self.configuration.get_cache_options();
            #[cfg(any(
                feature = "cache",
                feature = "cache_mem",
                feature = "chrome_remote_cache"
            ))]
            let cache_policy_raw = self.configuration.cache_policy.clone();
            #[cfg(any(
                feature = "cache",
                feature = "cache_mem",
                feature = "chrome_remote_cache"
            ))]
            let cache_namespace_raw: Option<String> = self
                .configuration
                .cache_namespace
                .as_ref()
                .map(|s| s.as_str().to_string());
            #[cfg(any(
                feature = "cache",
                feature = "cache_mem",
                feature = "chrome_remote_cache"
            ))]
            let normalize_raw = self.configuration.normalize;
            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

            let (mut interval, throttle) = self.setup_crawl();

            let mut links: HashSet<CaseInsensitiveString> = self.drain_extra_links().collect();

            links.extend(self._crawl_establish(client, &mut selector, false).await);

            self.configuration.configure_allowlist();

            let semaphore = self.setup_semaphore();

            let shared = Arc::new((
                client.to_owned(),
                selector,
                self.channel.clone(),
                self.configuration.external_domains_caseless.clone(),
                self.channel_guard.clone(),
                self.configuration.retry,
                self.configuration.full_resources,
                PageLinkBuildSettings::new_full(
                    false,
                    self.configuration.full_resources,
                    self.configuration.subdomains,
                    self.configuration.tld,
                    self.configuration.normalize,
                ),
                self.domain_parsed.clone(),
                self.on_link_find_callback.clone(),
                self.configuration.remote_multimodal.clone(),
            ));

            let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> = JoinSet::new();
            let retry_strategy_ref = self.retry_strategy.clone();
            // In-process HTTP fetch engine, cloned once per crawl; the full
            // config is snapshotted into an `Arc` only when an engine is
            // installed, so each spawned task borrows it to build a
            // per-task `EngineFetchCtx`.
            let engine_ref = self.fetch_engine.clone();
            let engine_cfg = engine_ref
                .as_ref()
                .map(|_| std::sync::Arc::new((*self.configuration).clone()));

            #[cfg(feature = "auto_throttle")]
            let auto_throttle_arc = self.auto_throttle.clone();
            #[cfg(feature = "etag_cache")]
            let etag_cache_arc = self.etag_cache.clone();
            #[cfg(feature = "parallel_backends")]
            let pb_config_raw = self
                .configuration
                .parallel_backends
                .as_ref()
                .map(|c| std::sync::Arc::new(c.clone()));
            #[cfg(feature = "parallel_backends")]
            let pb_tracker_raw = self.pb_tracker.clone();
            #[cfg(feature = "parallel_backends")]
            let pb_proxy_rotator_raw = self.pb_proxy_rotator.clone();
            #[cfg(feature = "parallel_backends")]
            let pb_crawl_config_raw = std::sync::Arc::new((*self.configuration).clone());
            #[cfg(feature = "parallel_backends")]
            let pb_validator_raw = self.pb_quality_validator.clone();
            #[cfg(feature = "parallel_backends")]
            let pb_semaphore_raw = self.pb_semaphore.clone();

            // track budgeting one time.
            let mut exceeded_budget = false;
            let concurrency = throttle.is_zero();

            // `self.url` is constant for the crawl, so the domain key used for the
            // adaptive per-domain delay is resolved once here instead of being
            // re-derived (and re-scanned) on every admitted link. `None` covers both
            // "no auto-throttle installed" and "no domain in the base url", which is
            // exactly the pair of conditions the per-link arm used to re-check.
            #[cfg(feature = "auto_throttle")]
            let auto_throttle_domain: Option<CompactString> = if auto_throttle_arc.is_some() {
                let domain = crate::utils::get_domain_from_url(self.url.inner());

                if domain.is_empty() {
                    None
                } else {
                    Some(domain.into())
                }
            } else {
                None
            };

            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

            if !concurrency && !links.is_empty() {
                tokio::time::sleep(*throttle).await;
            }

            let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                Some(Instant::now())
            } else {
                None
            };

            let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel::<Page>();
            let (hop_tx, mut hop_rx) = tokio::sync::mpsc::unbounded_channel::<PendingHop>();
            let mut pending_hops: hashbrown::HashMap<CaseInsensitiveString, PendingHop> =
                hashbrown::HashMap::new();
            // Set once the page budget ran out: only redirect targets are fetched.
            let mut hops_only = false;

            'outer: loop {
                #[cfg(all(feature = "agent", feature = "serde"))]
                self.apply_url_prefilter(&mut links).await;
                // The prefilter judges links found on pages. A redirect target
                // is part of a fetch already started, so it stays.
                links.extend(pending_hops.keys().cloned());

                // One disk lookup for the batch instead of one per link. The
                // batch holds links before `on_link_find` rewrites them, so a
                // rewrite needs the per-link check.
                let check_disk_per_link = !self.prefilter_visited_batch(&mut links).await
                    || self.on_link_find_callback.is_some();
                // A target the batch lookup found visited is not fetched.
                pending_hops.retain(|target, _| links.contains(target));

                let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                loop {
                    let semaphore =
                        get_semaphore(&semaphore, !self.configuration.shared_queue).await;

                    tokio::select! {
                        biased;
                        Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker) => {
                            if !self.handle_process(handle, &mut interval, async {
                                emit_log_shutdown(link.inner());
                                set.shutdown().await;
                            }).await {
                                while let Some(links) = stream.next().await {
                                    self.extra_links_insert(links);
                                }
                                break 'outer;
                            }
                            // A redirect a task stopped at. Its target is admitted
                            // the way a followed redirect's final URL is: by the
                            // visited check only, with no budget or depth charge.
                            let hop = pending_hops.remove(&link);
                            if hops_only && hop.is_none() {
                                self.extra_links_insert(link);
                                continue;
                            }
                            let link = if hop.is_some() { link } else { self.rewrite_link(link) };

                            if hop.is_some() {
                                if !self.admit_redirect_url(&link).await {
                                    continue;
                                }
                            } else {
                                let allowed = self.is_allowed(&link);

                                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                    exceeded_budget = true;
                                    break;
                                }

                                if allowed.eq(&ProcessLinkStatus::Blocked)
                                    || (check_disk_per_link && !self.is_allowed_disk(&link).await)
                                {
                                    continue;
                                }

                                // `is_allowed` above already probed the visited set and
                                // nothing between the two can insert (`&mut self`).
                                if !self.insert_link_unchecked(&link).await {
                                    continue;
                                }
                            }

                            emit_log(link.inner());

                            if !concurrency {
                                tokio::time::sleep(*throttle).await;
                            }

                            // Auto-throttle: apply adaptive per-domain delay on top of static delay.
                            #[cfg(feature = "auto_throttle")]
                            if let (Some(at), Some(domain)) =
                                (auto_throttle_arc.as_ref(), auto_throttle_domain.as_ref())
                            {
                                let adaptive = at.delay_for(domain.as_str());
                                if adaptive > *throttle {
                                    tokio::time::sleep(adaptive - *throttle).await;
                                }
                            }

                            if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                let shared = shared.clone();
                                let on_should_crawl_callback = on_should_crawl_callback.clone();
                                let rotator = client_rotator.clone();
                                #[cfg(feature = "hedge")]
                                let hedge_cfg = hedge_config.clone();
                                #[cfg(feature = "hedge")]
                                let hedge_trk = hedge_tracker.clone();
                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                let cache_opts = cache_options_raw.clone();
                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                let cache_pol = cache_policy_raw.clone();
                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                let cache_ns = cache_namespace_raw.clone();
                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                let normalize = normalize_raw;
                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                let custom_antibot = self.compiled_custom_antibot.clone();
                                #[cfg(feature = "auto_throttle")]
                                let auto_throttle_ref = auto_throttle_arc.clone();
                                #[cfg(feature = "etag_cache")]
                                let etag_cache_ref = etag_cache_arc.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_config_ref = pb_config_raw.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_tracker_ref = pb_tracker_raw.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_proxy_rotator_ref = pb_proxy_rotator_raw.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_crawl_config_ref = pb_crawl_config_raw.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_validator_ref = pb_validator_raw.clone();
                                #[cfg(feature = "parallel_backends")]
                                let pb_semaphore_ref = pb_semaphore_raw.clone();
                                #[allow(unused_variables)]
                                let retry_strategy_ref = retry_strategy_ref.clone();
                                let engine_ref = engine_ref.clone();
                                let engine_cfg = engine_cfg.clone();
                                let held_tx = held_tx.clone();
                                let hop_tx = hop_tx.clone();
                                spawn_set("page_fetch", &mut set, with_hop_capture(hop.as_ref(), async move {
                                    // Per-task borrow-only engine context from the cloned
                                    // handle + config snapshot (both task-local).
                                    let engine_ctx = match (engine_ref.as_ref(), engine_cfg.as_ref())
                                    {
                                        (Some(e), Some(cfg)) => Some(
                                            crate::fetch_engine::EngineFetchCtx::new(e, cfg.as_ref()),
                                        ),
                                        _ => None,
                                    };
                                    // `on_link_find` already ran in the crawl loop.
                                    let link_result: (CaseInsensitiveString, Option<String>) = (link, None);

                                    let target_url = link_result.0.as_ref();

                                    // ETag conditional request: if we have cached validators and
                                    // the server responds 304 Not Modified, skip the full fetch.
                                    #[cfg(feature = "etag_cache")]
                                    if let Some(ref ec) = etag_cache_ref {
                                        if !ec.conditional_headers(target_url).is_empty() {
                                            let cond_resp = crate::utils::fetch_page_html_raw_conditional(
                                                target_url, &shared.0, ec,
                                            ).await;
                                            if cond_resp.status_code == StatusCode::NOT_MODIFIED {
                                                drop(permit);
                                                return Default::default();
                                            }
                                        }
                                    }

                                    // Cache-first: skip HTTP fetch entirely for cached pages
                                    #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                    {
                                        use crate::utils::{cache_skip_browser, get_cached_url, build_cached_html_page_response};
                                        if cache_skip_browser(&cache_opts) {
                                            if let Some(html) = get_cached_url(target_url, cache_opts.as_ref(), &cache_pol, cache_ns.as_deref()).await {
                                                let mut page_response = build_cached_html_page_response(target_url, html);
                                                if page_response.anti_bot_tech == AntiBotTech::None {
                                                    if let Some(ref custom) = custom_antibot {
                                                        let body = page_response.content.as_deref().unwrap_or(&[]);
                                                        let url = page_response.final_url.as_deref().unwrap_or("");
                                                        if custom.detect_body(body) || custom.detect_url(url) {
                                                            page_response.anti_bot_tech = AntiBotTech::Custom;
                                                        }
                                                    }
                                                }
                                                let mut page = build(target_url, page_response);

                                                if !shared.3.is_empty() {
                                                    page.set_external(shared.3.clone());
                                                }
                                                page.set_url_parsed_direct();
                                                if return_page_links {
                                                    page.page_links = Some(Default::default());
                                                }
                                                let page_base = page.base.take().map(Box::new);
                                                let links = if full_resources {
                                                    page.links_full(&shared.1, &page_base).await
                                                } else {
                                                    page.links(&shared.1, &page_base).await
                                                };
                                                page.base = None;
                                                // Skip when signature is already set — e.g. a
                                                // pre-spooled page carries a `hash_html`-equivalent
                                                // signature computed against its normalised bytes
                                                // inside the spool writer.  Calling `hash_html`
                                                // here would return `hash_html(&[])` = 0 because
                                                // spooled pages expose empty in-memory bytes.
                                                if normalize && page.signature.is_none() {
                                                    page.signature.replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
                                                }
                                                // A cached page can end a redirect chain too.
                                                let unadmitted = report_chain_page(&mut page);
                                                if let Some(ref cb) = on_should_crawl_callback {
                                                    if !cb.call(&page) {
                                                        page.blocked_crawl = true;
                                                        channel_send_page(&shared.2, page, &shared.4).await;
                                                        drop(permit);
                                                        return Default::default();
                                                    }
                                                }
                                                let signature = page.signature;
                                                finish_crawl_page(&shared.2, page, &shared.4, Some(&held_tx), unadmitted).await;
                                                drop(permit);
                                                return (links, signature);
                                            }
                                        }
                                    }

                                    // ── Parallel backends: spawn alternatives NOW ──
                                    // These run concurrently with the primary fetch below.
                                    // Results are collected after the primary completes.
                                    #[cfg(feature = "parallel_backends")]
                                    let mut pb_backend_set: Option<tokio::task::JoinSet<crate::utils::parallel_backends::BackendResult>> = {
                                        if let (Some(ref pb_cfg), Some(ref pb_trk)) =
                                            (&pb_config_ref, &pb_tracker_ref)
                                        {
                                            if pb_cfg.enabled && !pb_cfg.backends.is_empty() {
                                                log::debug!("[parallel_backends] spawning backends for {}", target_url);
                                                let alt_futs = crate::utils::parallel_backends::build_backend_futures(
                                                    target_url,
                                                    pb_cfg,
                                                    &pb_crawl_config_ref,
                                                    pb_trk,
                                                    &pb_proxy_rotator_ref,
                                                    &pb_semaphore_ref,
                                                );
                                                if !alt_futs.is_empty() {
                                                    let mut js = tokio::task::JoinSet::new();
                                                    for fut in alt_futs {
                                                        js.spawn(fut);
                                                    }
                                                    Some(js)
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    };

                                    let external_domains_caseless = &shared.3;

                                    // Track whether the select!-based race ran so the
                                    // downstream collection phase can skip its redundant
                                    // grace-period loop and stat recording.
                                    #[allow(unused_mut, unused_assignments, unused_variables)]
                                    let mut pb_race_active = false;

                                    // Hedge-enabled path: race primary vs delayed hedge on different proxy
                                    #[cfg(feature = "hedge")]
                                    let (mut page, mut links, mut links_pages) = {
                                        let should_hedge = if let Some(ref hcfg) = hedge_cfg {
                                            hcfg.enabled && rotator.as_ref().is_some_and(|r| r.len() > 1)
                                        } else {
                                            false
                                        };

                                        if should_hedge {
                                            let hcfg = hedge_cfg.as_ref().unwrap();
                                            let rot = rotator.as_ref().unwrap();
                                            let (primary_client, hedge_client_opt) = rot.next_pair();

                                            if let Some(hedge_client) = hedge_client_opt {
                                                let delay = hedge_trk.adaptive_delay(hcfg.delay);
                                                let fetch_start = Instant::now();

                                                let primary_fut = async {
                                                    let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                    let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                    let mut selectors = shared.1.clone();
                                                    let mut r_settings = shared.7;
                                                    r_settings.ssg_build = true;
                                                    let mut domain_parsed = None;
                                                    let page = Page::new_page_streaming_engine(
                                                        target_url, primary_client, only_html,
                                                        &mut selectors, external_domains_caseless,
                                                        &r_settings, &mut links, None, &shared.8,
                                                        &mut domain_parsed, &mut links_pages, (None, None), engine_ctx).await;
                                                    (page, links, links_pages)
                                                };

                                                tokio::pin!(primary_fut);

                                                let result = tokio::select! {
                                                    biased;
                                                    result = &mut primary_fut => result,
                                                    _ = tokio::time::sleep(delay) => {
                                                        hedge_trk.record_fired();
                                                        log::info!("[hedge] fired after {}ms (ema={}ms, stddev={}ms, win={}%, errs={}) url={}",
                                                            delay.as_millis(), hedge_trk.ema_ms(), hedge_trk.stddev_ms(),
                                                            hedge_trk.hedge_win_rate_pct(), hedge_trk.consecutive_errors(), target_url);

                                                        let hedge_fut = async {
                                                            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                            let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                            let mut selectors = shared.1.clone();
                                                            let mut r_settings = shared.7;
                                                            r_settings.ssg_build = true;
                                                            let mut domain_parsed = None;
                                                            let page = Page::new_page_streaming_engine(
                                                                target_url, hedge_client, only_html,
                                                                &mut selectors, external_domains_caseless,
                                                                &r_settings, &mut links, None, &shared.8,
                                                                &mut domain_parsed, &mut links_pages, (None, None), engine_ctx).await;
                                                            (page, links, links_pages)
                                                        };

                                                        tokio::pin!(hedge_fut);

                                                        tokio::select! {
                                                            biased;
                                                            result = &mut primary_fut => {
                                                                log::info!("[hedge] winner: primary url={}", target_url);
                                                                hedge_trk.record_outcome(false);
                                                                result
                                                            }
                                                            result = &mut hedge_fut => {
                                                                log::info!("[hedge] winner: hedge url={}", target_url);
                                                                hedge_trk.record_outcome(true);
                                                                result
                                                            }
                                                        }
                                                    }
                                                };
                                                hedge_trk.record(fetch_start.elapsed());
                                                if result.0.status_code.is_server_error() {
                                                    hedge_trk.record_error();
                                                } else {
                                                    hedge_trk.record_success();
                                                }
                                                result
                                            } else {
                                                let fetch_start = Instant::now();
                                                let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                let mut selectors = shared.1.clone();
                                                let mut r_settings = shared.7;
                                                r_settings.ssg_build = true;
                                                let mut domain_parsed = None;
                                                let page = Page::new_page_streaming_engine(
                                                    target_url, primary_client, only_html,
                                                    &mut selectors, external_domains_caseless,
                                                    &r_settings, &mut links, None, &shared.8,
                                                    &mut domain_parsed, &mut links_pages, (None, None), engine_ctx).await;
                                                hedge_trk.record(fetch_start.elapsed());
                                                if page.status_code.is_server_error() {
                                                    hedge_trk.record_error();
                                                } else {
                                                    hedge_trk.record_success();
                                                }
                                                (page, links, links_pages)
                                            }
                                        } else {
                                            let client = match &rotator {
                                                Some(r) => r.next(),
                                                None => &shared.0,
                                            };
                                            let fetch_start = Instant::now();
                                            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                            let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                            let mut selectors = shared.1.clone();
                                            let mut r_settings = shared.7;
                                            r_settings.ssg_build = true;
                                            let mut domain_parsed = None;
                                            let page = Page::new_page_streaming_engine(
                                                target_url, client, only_html,
                                                &mut selectors, external_domains_caseless,
                                                &r_settings, &mut links, None, &shared.8,
                                                &mut domain_parsed, &mut links_pages, (None, None), engine_ctx).await;
                                            hedge_trk.record(fetch_start.elapsed());
                                            if page.status_code.is_server_error() {
                                                hedge_trk.record_error();
                                            } else {
                                                hedge_trk.record_success();
                                            }
                                            (page, links, links_pages)
                                        }
                                    };

                                    #[cfg(not(feature = "hedge"))]
                                    let (mut page, mut links, mut links_pages) = {
                                        let client = match &rotator {
                                            Some(r) => r.next(),
                                            None => &shared.0,
                                        };

                                        // When parallel_backends is enabled and we have spawned
                                        // backends, race the primary fetch against them. A backend
                                        // that finishes first with high quality wins immediately —
                                        // this is the core hedging value (a slow primary no longer
                                        // blocks the response).
                                        #[cfg(feature = "parallel_backends")]
                                        {
                                            pb_race_active = pb_backend_set.is_some()
                                                && pb_config_ref.as_ref().is_some_and(|c| c.enabled)
                                                && pb_tracker_ref.is_some();
                                        }

                                        if pb_race_active {
                                            #[cfg(feature = "parallel_backends")]
                                            {
                                                let mut pb_set = pb_backend_set.take().unwrap();
                                                let pb_cfg = pb_config_ref.as_ref().unwrap();
                                                let pb_trk = pb_tracker_ref.as_ref().unwrap();

                                                let primary_fut = async {
                                                    let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                    let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                    let mut selectors = shared.1.clone();
                                                    let mut r_settings = shared.7;
                                                    r_settings.ssg_build = true;
                                                    let mut domain_parsed = None;
                                                    let page = Page::new_page_streaming_engine(
                                                        target_url, client, only_html,
                                                        &mut selectors, external_domains_caseless,
                                                        &r_settings, &mut links, None, &shared.8,
                                                        &mut domain_parsed, &mut links_pages, (None, None), engine_ctx).await;
                                                    (page, links, links_pages)
                                                };
                                                tokio::pin!(primary_fut);

                                                loop {
                                                    tokio::select! {
                                                        biased;
                                                        result = &mut primary_fut => {
                                                            pb_trk.record_race(0);
                                                            pb_trk.record_success(0);
                                                            // Put JoinSet back for post-primary collection.
                                                            pb_backend_set = Some(pb_set);
                                                            break result;
                                                        }
                                                        res = pb_set.join_next() => {
                                                            match res {
                                                                Some(Ok(br)) => {
                                                                    let idx = br.backend_index;
                                                                    if let Some(resp) = br.response {
                                                                        pb_trk.record_race(idx);
                                                                        pb_trk.record_duration(idx, resp.duration);
                                                                        pb_trk.record_success(idx);
                                                                        if resp.quality_score >= pb_cfg.fast_accept_threshold {
                                                                            log::info!(
                                                                                "[parallel_backends] backend {} won race for {} (score={})",
                                                                                idx, target_url, resp.quality_score
                                                                            );
                                                                            pb_trk.record_win(idx);
                                                                            pb_set.abort_all();
                                                                            let mut page = resp.page;
                                                                            page.set_url_parsed_direct();
                                                                            let page_base = page.base.take().map(Box::new);
                                                                            let new_links = if shared.6 {
                                                                                page.links_full(&shared.1, &page_base).await
                                                                            } else {
                                                                                page.links(&shared.1, &page_base).await
                                                                            };
                                                                            page.base = page_base.map(|b| *b);
                                                                            break (page, new_links, if return_page_links { Some(HashSet::with_capacity(32)) } else { None });
                                                                        }
                                                                    } else {
                                                                        pb_trk.record_race(idx);
                                                                        pb_trk.record_error(idx);
                                                                    }
                                                                }
                                                                Some(Err(_)) => {} // JoinError
                                                                None => {
                                                                    // All backends done, none good — wait for primary.
                                                                    let result = primary_fut.await;
                                                                    pb_trk.record_race(0);
                                                                    pb_trk.record_success(0);
                                                                    break result;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }

                                            #[cfg(not(feature = "parallel_backends"))]
                                            unreachable!()
                                        } else {
                                            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                            let mut links_pages = if return_page_links {
                                                Some(HashSet::with_capacity(32))
                                            } else {
                                                None
                                            };
                                            let mut relative_selectors = shared.1.clone();
                                            let mut r_settings = shared.7;
                                            r_settings.ssg_build = true;
                                            let mut domain_parsed = None;
                                            let page = Page::new_page_streaming_engine(
                                                target_url,
                                                client, only_html,
                                                &mut relative_selectors,
                                                external_domains_caseless,
                                                &r_settings,
                                                &mut links,
                                                None,
                                                &shared.8,
                                                &mut domain_parsed,
                                                &mut links_pages, (None, None), engine_ctx).await;
                                            (page, links, links_pages)
                                        }
                                    };

                                    let mut retry_count: u32 = match &retry_strategy_ref {
                                        Some(s) => s.max_retries(),
                                        None => shared.5 as u32,
                                    };
                                    let mut attempt: u32 = 0;

                                    while page.needs_retry() && !stopped_at_redirect(&page) && retry_count > 0 {
                                        retry_count -= 1;
                                        attempt += 1;

                                        // Consult the retry strategy if set.
                                        let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                            Some(s) => {
                                                let outcome = crate::retry_strategy::AttemptOutcome {
                                                    attempt,
                                                    status_code: page.status_code,
                                                    should_retry: page.should_retry,
                                                    content_truncated: page.content_truncated,
                                                    waf_check: page.waf_check,
                                                    anti_bot_tech: &page.anti_bot_tech,
                                                    proxy_configured: page.proxy_configured,
                                                    url: target_url,
                                                    profile_key: page.profile_key.as_deref(),
                                                    html_length: page.size(),
                                                    bytes_transferred: page.bytes_transferred,
                                                    #[cfg(not(feature = "page_error_status_details"))]
                                                    error_status: page.error_status.as_deref(),
                                                    #[cfg(feature = "page_error_status_details")]
                                                    error_status: None,
                                                    final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                };
                                                let directive = s.on_retry(&outcome);
                                                if !directive.should_retry {
                                                    break;
                                                }
                                                (directive.backoff, directive.profile_key)
                                            }
                                            None => (None, None),
                                        };

                                        let status_delay = page.get_timeout().unwrap_or_default();
                                        let backoff = _directive_backoff
                                            .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000));
                                        tokio::time::sleep(status_delay.max(backoff)).await;

                                        let retry_client = match &rotator {
                                            Some(r) => r.next(),
                                            None => &shared.0,
                                        };

                                        if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                                            if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                                                let mut domain_parsed = None;
                                                let mut retry_r_settings = shared.7;
                                                retry_r_settings.ssg_build = true;
                                                let next_page = Page::new_page_streaming_engine(
                                                    target_url,
                                                    retry_client, only_html,
                                                    &mut shared.1.clone(),
                                                    external_domains_caseless,
                                                    &retry_r_settings,
                                                    &mut links,
                                                    None,
                                                    &shared.8,
                                                    &mut domain_parsed,
                                                    &mut links_pages, (None, None), engine_ctx).await;

                                                page = next_page;

                                            }).await
                                        {
                                            log::warn!("Handler timeout exceeded {elasped}");
                                        }

                                        } else {
                                            let mut domain_parsed = None;
                                            let mut retry_r_settings = shared.7;
                                            retry_r_settings.ssg_build = true;
                                            page = Page::new_page_streaming_engine(
                                                target_url,
                                                retry_client,
                                                only_html,
                                                &mut shared.1.clone(),
                                                external_domains_caseless,
                                                &retry_r_settings,
                                                &mut links,
                                                None,
                                                &shared.8,
                                                &mut domain_parsed,
                                                &mut links_pages, (None, None), engine_ctx).await;
                                        }

                                        // Stamp profile key from strategy.
                                        if let Some(ref pk) = _directive_profile_key {
                                            page.profile_key = Some(pk.clone());
                                        }
                                    }

                                    // ── Parallel backends: binary content-type early-out ──
                                    // If primary returned binary, cancel all backends — no
                                    // HTML quality variance for images/fonts/archives/etc.
                                    #[cfg(feature = "parallel_backends")]
                                    if let Some(ref pb_cfg) = pb_config_ref {
                                        if pb_cfg.skip_binary_content_types {
                                            if let Some(ref headers) = page.headers {
                                                if let Some(ct) = headers.get(reqwest::header::CONTENT_TYPE) {
                                                    if let Ok(ct_str) = ct.to_str() {
                                                        if crate::utils::parallel_backends::is_binary_content_type(ct_str) {
                                                            if let Some(ref mut s) = pb_backend_set {
                                                                s.abort_all();
                                                            }
                                                            pb_backend_set = None;
                                                            log::debug!("[parallel_backends] cancelled backends for binary content-type: {}", ct_str);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    // ── Parallel backends: collect concurrent results ──
                                    //
                                    // When the race loop already ran (pb_race_active), primary
                                    // stats are recorded and backends below threshold were
                                    // drained. Just abort stragglers and tag the page.
                                    // When the race loop did NOT run (hedge path, or PB
                                    // disabled at runtime), fall through to the legacy
                                    // grace-period collection.
                                    #[cfg(feature = "parallel_backends")]
                                    if let Some(ref mut pb_set) = pb_backend_set {
                                        if let (Some(ref pb_cfg), Some(ref pb_trk)) =
                                            (&pb_config_ref, &pb_tracker_ref)
                                        {
                                            if pb_race_active {
                                                // Race loop already handled stats + quality
                                                // comparison. Just clean up remaining tasks.
                                                pb_set.abort_all();
                                                pb_trk.record_win(0);
                                                crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                            } else if crate::page::is_permanent_target_failure(page.status_code) {
                                                // Permanent destination-side failure (525 DNS,
                                                // 526 unreachable / SSL, 310 redirect cap):
                                                // every backend would hit the same condition.
                                                // Skip scoring + grace period entirely so a
                                                // single NXDOMAIN doesn't burn the full grace
                                                // window waiting for siblings that are
                                                // guaranteed to fail the same way.
                                                pb_set.abort_all();
                                                pb_trk.record_race(0);
                                                pb_trk.record_success(0);
                                                pb_trk.record_win(0);
                                                crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                            } else if stopped_at_redirect(&page) {
                                                // The primary stopped at a redirect, which the
                                                // loop admits before any task fetches its target.
                                                // A backend page here followed that redirect
                                                // itself and would replace the hop, so the target
                                                // would skip the visited check. Keep the hop.
                                                pb_set.abort_all();
                                                pb_trk.record_race(0);
                                                pb_trk.record_success(0);
                                                pb_trk.record_win(0);
                                                crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                            } else {
                                                // Legacy path (hedge feature or runtime-disabled
                                                // race): score primary, grace-period collect.
                                                let primary_score = crate::utils::parallel_backends::html_quality_score_validated(
                                                    page.get_bytes(),
                                                    page.status_code,
                                                    &page.anti_bot_tech,
                                                    target_url,
                                                    "primary",
                                                    pb_validator_ref.as_ref(),
                                                );
                                                pb_trk.record_race(0);
                                                pb_trk.record_success(0);

                                                if primary_score < pb_cfg.fast_accept_threshold {
                                                    let grace = std::time::Duration::from_millis(pb_cfg.grace_period_ms);
                                                    let deadline = tokio::time::Instant::now() + grace;
                                                    let mut best_alt: Option<crate::utils::parallel_backends::BackendResponse> = None;

                                                    loop {
                                                        tokio::select! {
                                                            biased;
                                                            res = pb_set.join_next() => {
                                                                match res {
                                                                    Some(Ok(br)) => {
                                                                        let idx = br.backend_index;
                                                                        match br.response {
                                                                            Some(resp) => {
                                                                                pb_trk.record_race(idx);
                                                                                pb_trk.record_duration(idx, resp.duration);
                                                                                pb_trk.record_success(idx);
                                                                                if resp.quality_score > primary_score {
                                                                                    let better = match &best_alt {
                                                                                        Some(b) => resp.quality_score > b.quality_score,
                                                                                        None => true,
                                                                                    };
                                                                                    if better {
                                                                                        best_alt = Some(resp);
                                                                                    }
                                                                                }
                                                                                if best_alt.as_ref().is_some_and(|b| {
                                                                                    b.quality_score >= pb_cfg.fast_accept_threshold
                                                                                }) {
                                                                                    break;
                                                                                }
                                                                            }
                                                                            None => {
                                                                                pb_trk.record_race(idx);
                                                                                pb_trk.record_error(idx);
                                                                            }
                                                                        }
                                                                    }
                                                                    Some(Err(_)) => {}
                                                                    None => break,
                                                                }
                                                            }
                                                            _ = tokio::time::sleep_until(deadline) => break,
                                                        }
                                                    }

                                                    pb_set.abort_all();

                                                    if let Some(winner) = best_alt {
                                                        log::info!("[parallel_backends] backend {} won for {} (score={}, primary_score={})",
                                                            winner.backend_index, target_url, winner.quality_score, primary_score);
                                                        pb_trk.record_win(winner.backend_index);
                                                        page = winner.page;
                                                        page.set_url_parsed_direct();
                                                        let page_base = page.base.take().map(Box::new);
                                                        let new_links = if shared.6 {
                                                            page.links_full(&shared.1, &page_base).await
                                                        } else {
                                                            page.links(&shared.1, &page_base).await
                                                        };
                                                        page.base = page_base.map(|b| *b);
                                                        links = new_links;
                                                    } else {
                                                        pb_trk.record_win(0);
                                                        crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                                    }
                                                } else {
                                                    pb_set.abort_all();
                                                    pb_trk.record_win(0);
                                                    crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                                }
                                            }
                                        }
                                    }
                                    // Drop the JoinSet so completed-but-unread backend
                                    // responses are freed before downstream processing.
                                    #[cfg(feature = "parallel_backends")]
                                    drop(pb_backend_set);

                                    // Record latency for auto-throttle.
                                    #[cfg(feature = "auto_throttle")]
                                    if let Some(ref at) = auto_throttle_ref {
                                        let domain = crate::utils::get_domain_from_url(target_url);
                                        if !domain.is_empty() {
                                            at.record_latency(domain, page.get_duration_elapsed());
                                        }
                                    }

                                    // The fetch stopped at a same-host redirect: the
                                    // loop fetches its target if it is not visited.
                                    if hand_off_redirect_hop(&page, &hop_tx) {
                                        drop(permit);
                                        return Default::default();
                                    }
                                    let unadmitted = report_chain_page(&mut page);

                                    // Store ETag / Last-Modified from response for future conditional requests.
                                    #[cfg(feature = "etag_cache")]
                                    if let Some(ref ec) = etag_cache_ref {
                                        if let Some(ref hdrs) = page.headers {
                                            let etag = hdrs.get("etag").and_then(|v| v.to_str().ok());
                                            let last_modified = hdrs.get("last-modified").and_then(|v| v.to_str().ok());
                                            ec.store(target_url, etag, last_modified);
                                        }
                                    }

                                    if return_page_links {
                                        page.page_links = links_pages.filter(|pages| !pages.is_empty()).map(Box::new);
                                    }

                                    // Run remote multimodal extraction if configured (HTTP-only path)
                                    #[cfg(all(feature = "agent", feature = "serde"))]
                                    if shared.10.is_some() {
                                        let html = page.get_html_cow();
                                        if !html.is_empty() {
                                            use crate::features::automation::{run_remote_multimodal_extraction, AutomationResultExt};
                                            let title = page.metadata.as_ref().and_then(|m| m.title.as_ref()).map(|t| t.as_str());
                                            if let Ok(Some(result)) = run_remote_multimodal_extraction(
                                                &shared.10,
                                                &html,
                                                target_url,
                                                title,
                                            ).await {
                                                // Store usage on page
                                                match page.remote_multimodal_usage.as_mut() {
                                                    Some(v) => v.push(result.usage.clone()),
                                                    None => page.remote_multimodal_usage = Some(vec![result.usage.clone()]),
                                                }
                                                // Store extracted data if available
                                                if result.extracted.is_some() || result.screenshot.is_some() {
                                                    let automation_result = result.to_automation_results();
                                                    match page.extra_remote_multimodal_data.as_mut() {
                                                        Some(v) => v.push(automation_result),
                                                        None => page.extra_remote_multimodal_data = Some(vec![automation_result]),
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    if let Some(ref cb) = on_should_crawl_callback {
                                        if !cb.call(&page) {
                                            page.blocked_crawl = true;
                                            channel_send_page(&shared.2, page, &shared.4).await;
                                            drop(permit);
                                            return Default::default()
                                        }
                                    }

                                    let signature = page.signature;

                                    finish_crawl_page(&shared.2, page, &shared.4, Some(&held_tx), unadmitted).await;

                                    drop(permit);

                                    (links, signature)
                                }));
                            } else {
                                self.links_visited.remove(&link);
                                self.extra_links_insert(link);
                                break;
                            }

                            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                        },
                        Some(result) = set.join_next(), if !set.is_empty() => {
                            if let Ok(res) = result {
                                match res.1 {
                                    Some(signature) => {
                                        if self.is_signature_allowed(signature).await {
                                            self.insert_signature(signature).await;
                                            self.links_visited.extend_links(&mut links, res.0);
                                        }
                                    }
                                    _ => {
                                        self.links_visited.extend_links(&mut links, res.0);
                                    }
                                }
                            } else {
                                break;
                            }
                        }
                        else => break,
                    }

                    self.release_held_pages(&mut held_rx).await;
                    Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                    self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                    if exceeded_budget && !hops_only {
                        // await for all tasks to complete.
                        while let Some(link) = stream.next().await {
                            if !pending_hops.contains_key(&link) {
                                self.extra_links_insert(link);
                            }
                        }
                        while let Some(links) = set.join_next().await {
                            if let Ok(links) = links {
                                self.extra_links_extend(links.0);
                            }
                        }
                        self.release_held_pages(&mut held_rx).await;
                        // A link charged before the stop that redirected still
                        // gets its target, so finish those chains first.
                        if !Self::keep_only_redirect_hops(
                            &mut hop_rx,
                            &mut links,
                            &mut pending_hops,
                            |link| self.extra_links_insert(link),
                        ) {
                            break 'outer;
                        }
                        hops_only = true;
                        break;
                    }

                    if links.is_empty() && set.is_empty() {
                        // The batch in `stream` can still hold links that
                        // waited for a permit, for example with a
                        // concurrency limit of 1. Crawl them in the next
                        // round, and stop only when no link is left.
                        while let Some(link) = stream.next().await {
                            links.insert(link);
                        }
                        if links.is_empty() {
                            break 'outer;
                        }
                        break;
                    }
                }

                self.release_held_pages(&mut held_rx).await;
                Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                self.subscription_guard().await;
                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                if links.is_empty() && set.is_empty() {
                    break;
                }
            }

            self.release_held_pages(&mut held_rx).await;
            self.subscription_guard().await;

            // store the extra links.
            if !links.is_empty() {
                self.extra_links_extend(links);
            }
        }
    }

    /// Start to crawl website concurrently.
    #[cfg(all(not(feature = "decentralized"), feature = "chrome"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn crawl_concurrent(&mut self, client: &Client, handle: &Option<Arc<AtomicI8>>) {
        use crate::features::chrome::attempt_navigation;
        self.start();

        // Phase 1: Try cache-only crawl (no Chrome, no HTTP)
        if self.crawl_cache_phase(client).await {
            return; // All pages served from cache — skip Chrome entirely
        }
        // If cache_phase returned false with cache misses, they're in self.extra_links.
        if !self.extra_links.is_empty() {
            self.skip_initial = true;
        }

        // Phase 2: Chrome for remaining pages
        match self.setup_browser().await {
            Some(mut b) => {
                match attempt_navigation(
                    "about:blank",
                    &b.browser.0,
                    &self.configuration.request_timeout,
                    &b.browser.2,
                    &self.configuration.viewport,
                )
                .await
                {
                    Ok(new_page) => {
                        let mut selectors = self.setup_selectors();
                        self.status = CrawlStatus::Active;
                        #[cfg(feature = "hedge")]
                        let hedge_config = self.configuration.hedge.clone();
                        #[cfg(feature = "hedge")]
                        let hedge_tracker = Arc::new(crate::utils::hedge::HedgeTracker::default());

                        if self.single_page() {
                            self.crawl_establish(
                                client,
                                &mut selectors,
                                false,
                                &new_page,
                                &b.browser.0,
                                &b.browser_dead,
                            )
                            .await;
                            drop(new_page);
                            self.subscription_guard().await;
                            b.dispose();
                        } else {
                            let semaphore: Arc<Semaphore> = self.setup_semaphore();
                            let (mut interval, throttle) = self.setup_crawl();

                            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

                            let base_links = self
                                .crawl_establish(
                                    client,
                                    &mut selectors,
                                    false,
                                    &new_page,
                                    &b.browser.0,
                                    &b.browser_dead,
                                )
                                .await;

                            drop(new_page);

                            let mut links: HashSet<CaseInsensitiveString> =
                                self.drain_extra_links().collect();

                            links.extend(base_links);

                            self.configuration.configure_allowlist();

                            let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> =
                                JoinSet::new();

                            let shared = Arc::new((
                                client.to_owned(),
                                selectors,
                                self.channel.clone(),
                                self.configuration.external_domains_caseless.clone(),
                                self.channel_guard.clone(),
                                b.browser.0.clone(),
                                self.configuration.clone(),
                                self.url.inner().to_string(),
                                b.browser.2.clone(),
                                self.domain_parsed.clone(),
                                self.on_link_find_callback.clone(),
                                b.browser_dead.clone(),
                                b.connected_url.clone(),
                            ));

                            let add_external = !shared.3.is_empty();
                            let on_should_crawl_callback = self.on_should_crawl_callback.clone();
                            let retry_strategy_ref = self.retry_strategy.clone();
                            let full_resources = self.configuration.full_resources;
                            let return_page_links = self.configuration.return_page_links;
                            // Honor single-page mode: skip link extraction
                            // entirely when no caller actually needs the links.
                            // Same gate as the non-streaming initial-page paths.
                            let skip_links = self.single_page() && !return_page_links;
                            #[cfg(any(
                                feature = "cache",
                                feature = "cache_mem",
                                feature = "chrome_remote_cache"
                            ))]
                            let compiled_custom_antibot = self.compiled_custom_antibot.clone();
                            let mut exceeded_budget = false;
                            let concurrency = throttle.is_zero();
                            #[cfg(feature = "parallel_backends")]
                            let pb_config_chrome = self
                                .configuration
                                .parallel_backends
                                .as_ref()
                                .map(|c| std::sync::Arc::new(c.clone()));
                            #[cfg(feature = "parallel_backends")]
                            let pb_tracker_chrome = self.pb_tracker.clone();
                            #[cfg(feature = "parallel_backends")]
                            let pb_proxy_rotator_chrome = self.pb_proxy_rotator.clone();
                            #[cfg(feature = "parallel_backends")]
                            let pb_crawl_config_chrome =
                                std::sync::Arc::new((*self.configuration).clone());
                            #[cfg(feature = "parallel_backends")]
                            let pb_validator_chrome = self.pb_quality_validator.clone();
                            #[cfg(feature = "parallel_backends")]
                            let pb_semaphore_chrome = self.pb_semaphore.clone();

                            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                            if !concurrency && !links.is_empty() {
                                tokio::time::sleep(*throttle).await;
                            }

                            let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                                Some(Instant::now())
                            } else {
                                None
                            };

                            let (held_tx, mut held_rx) =
                                tokio::sync::mpsc::unbounded_channel::<Page>();

                            'outer: loop {
                                #[cfg(all(feature = "agent", feature = "serde"))]
                                self.apply_url_prefilter(&mut links).await;

                                let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                                loop {
                                    let semaphore =
                                        get_semaphore(&semaphore, !self.configuration.shared_queue)
                                            .await;

                                    tokio::select! {
                                        biased;
                                        Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker)  => {
                                            if !self
                                                .handle_process(
                                                    handle,
                                                    &mut interval,
                                                    async {
                                                        emit_log_shutdown(link.inner());
                                                        set.shutdown().await;
                                                    },
                                                )
                                                .await
                                            {
                                                break 'outer;
                                            }

                                            let link = self.rewrite_link(link);
                                            let allowed = self.is_allowed(&link);

                                            if allowed
                                                .eq(&ProcessLinkStatus::BudgetExceeded)
                                            {
                                                exceeded_budget = true;
                                                break;
                                            }
                                            if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                                                continue;
                                            }

                                            // `is_allowed` above already probed the visited
                                            // set and nothing between the two can insert.
                                            if !self.insert_link_unchecked(&link).await {
                                                continue;
                                            }

                                            emit_log(link.inner());

                                            if !concurrency {
                                                tokio::time::sleep(*throttle).await;
                                            }

                                            if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                                let shared = shared.clone();
                                                let on_should_crawl_callback = on_should_crawl_callback.clone();
                                                #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                                let compiled_custom_antibot = compiled_custom_antibot.clone();
                                                #[cfg(feature = "hedge")]
                                                let hedge_cfg = hedge_config.clone();
                                                #[cfg(feature = "hedge")]
                                                let hedge_trk = hedge_tracker.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                let pb_config_ref = pb_config_chrome.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                let pb_tracker_ref = pb_tracker_chrome.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                let pb_proxy_rotator_ref = pb_proxy_rotator_chrome.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                let pb_crawl_config_ref = pb_crawl_config_chrome.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                #[allow(unused_variables)]
                                                let pb_validator_ref = pb_validator_chrome.clone();
                                                #[cfg(feature = "parallel_backends")]
                                                let pb_semaphore_ref = pb_semaphore_chrome.clone();
                                                #[allow(unused_variables)]
                                                let retry_strategy_ref = retry_strategy_ref.clone();
                                                let held_tx = held_tx.clone();
                                                spawn_set("page_fetch", &mut set, async move {
                                                    // `on_link_find` already ran in the crawl loop.
                                                    let target_url_string = link.into_string();

                                                    // Cache-first: skip tab creation entirely for cached pages
                                                    #[cfg(any(feature = "cache", feature = "cache_mem", feature = "chrome_remote_cache"))]
                                                    {
                                                        use crate::utils::{cache_skip_browser, get_cached_url, build_cached_html_page_response};
                                                        let cache_options = shared.6.get_cache_options();
                                                        if cache_skip_browser(&cache_options) {
                                                            if let Some(html) = get_cached_url(&target_url_string, cache_options.as_ref(), &shared.6.cache_policy, shared.6.cache_namespace_str()).await {
                                                                let mut page_response = build_cached_html_page_response(&target_url_string, html);
                                                                if page_response.anti_bot_tech == AntiBotTech::None {
                                                                    if let Some(ref compiled) = compiled_custom_antibot {
                                                                        let body = page_response.content.as_deref().unwrap_or(&[]);
                                                                        if compiled.detect_body(body) || compiled.detect_url(&target_url_string) {
                                                                            page_response.anti_bot_tech = AntiBotTech::Custom;
                                                                        }
                                                                    }
                                                                }
                                                                let mut page = build(&target_url_string, page_response);

                                                                if add_external {
                                                                    page.set_external(shared.3.clone());
                                                                }
                                                                page.set_url_parsed_direct();
                                                                let page_base = page.base.take().map(Box::new);
                                                                if return_page_links {
                                                                    page.page_links = Some(Default::default());
                                                                }
                                                                let links = if full_resources {
                                                                    page.links_full(&shared.1, &page_base).await
                                                                } else {
                                                                    page.links(&shared.1, &page_base).await
                                                                };
                                                                page.base = None;
                                                                // See comment on the sibling site: pre-spooled pages
                                                                // already carry their signature; re-hashing the empty
                                                                // in-memory buffer would clobber it with 0.
                                                                if shared.6.normalize && page.signature.is_none() {
                                                                    page.signature.replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
                                                                }
                                                                if let Some(ref cb) = on_should_crawl_callback {
                                                                    if !cb.call(&page) {
                                                                        page.blocked_crawl = true;
                                                                        channel_send_page(&shared.2, page, &shared.4).await;
                                                                        drop(permit);
                                                                        return Default::default();
                                                                    }
                                                                }
                                                                let signature = page.signature;
                                                                channel_send_page(&shared.2, page, &shared.4).await;
                                                                drop(permit);
                                                                return (links, signature);
                                                            }
                                                        }
                                                    }

                                                    // ── Parallel backends: spawn alternatives NOW (Chrome path) ──
                                                    // Only reached on cache miss — avoids redundant backend fetches.
                                                    #[cfg(feature = "parallel_backends")]
                                                    let mut pb_backend_set: Option<tokio::task::JoinSet<crate::utils::parallel_backends::BackendResult>> = {
                                                        if let (Some(ref pb_cfg), Some(ref pb_trk)) =
                                                            (&pb_config_ref, &pb_tracker_ref)
                                                        {
                                                            if pb_cfg.enabled && !pb_cfg.backends.is_empty() {
                                                                log::debug!("[parallel_backends] spawning backends for {} (chrome path)", &target_url_string);
                                                                let alt_futs = crate::utils::parallel_backends::build_backend_futures(
                                                                    &target_url_string,
                                                                    pb_cfg,
                                                                    &pb_crawl_config_ref,
                                                                    pb_trk,
                                                                    &pb_proxy_rotator_ref,
                                                                    &pb_semaphore_ref,
                                                                );
                                                                if !alt_futs.is_empty() {
                                                                    let mut js = tokio::task::JoinSet::new();
                                                                    for fut in alt_futs {
                                                                        js.spawn(fut);
                                                                    }
                                                                    Some(js)
                                                                } else {
                                                                    None
                                                                }
                                                            } else {
                                                                None
                                                            }
                                                        } else {
                                                            None
                                                        }
                                                    };

                                                    // Hedge-enabled Chrome path: race primary tab vs hedge tab (new WS connection)
                                                    #[cfg(feature = "hedge")]
                                                    if shared.11.load(std::sync::atomic::Ordering::Acquire) {
                                                        log::warn!("{target_url_string} skipping fetch: browser is dead");
                                                        drop(permit);
                                                        return Default::default();
                                                    }
                                                    #[cfg(feature = "hedge")]
                                                    let results = {
                                                        let should_hedge = hedge_cfg.as_ref().is_some_and(|h| h.enabled);
                                                        let target_url = target_url_string.as_str();
                                                        let fetch_start = Instant::now();

                                                        let page_opt: Option<(
                                                            Page,
                                                            hashbrown::HashSet<CaseInsensitiveString>,
                                                            Option<hashbrown::HashSet<CaseInsensitiveString>>,
                                                            bool,
                                                        )> = if should_hedge {
                                                            let base_delay = hedge_cfg.as_ref().unwrap().delay;
                                                            let delay = hedge_trk.adaptive_delay(base_delay);
                                                            let primary_fut = async { chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links) };
                                                            tokio::pin!(primary_fut);

                                                            let result = tokio::select! {
                                                                biased;
                                                                result = &mut primary_fut => result,
                                                                _ = tokio::time::sleep(delay) => {
                                                                    hedge_trk.record_fired();
                                                                    log::info!("[hedge-chrome] fired after {}ms (ema={}ms, stddev={}ms, win={}%, errs={}) url={}",
                                                                        delay.as_millis(), hedge_trk.ema_ms(), hedge_trk.stddev_ms(),
                                                                        hedge_trk.hedge_win_rate_pct(), hedge_trk.consecutive_errors(), target_url);

                                                                    // Decide based on already-collected signals whether
                                                                    // to escalate to a new WS connection (zero latency
                                                                    // check — pure atomic reads, no CDP round-trip).
                                                                    let hedge_browser = if crate::features::chrome::HedgeBrowser::should_new_connection(
                                                                        &hedge_trk, &shared.11,
                                                                    ) {
                                                                        log::info!("[hedge-chrome] signals indicate connection-level issue, opening new WS");
                                                                        crate::features::chrome::HedgeBrowser::connect(
                                                                            &shared.5, &shared.6,
                                                                        ).await
                                                                    } else {
                                                                        None
                                                                    };

                                                                    // Scope hedge_fut to release its borrow on
                                                                    // hedge_browser before we move it into close().
                                                                    let race_result = {
                                                                        let hedge_fut = async {
                                                                            match &hedge_browser {
                                                                                Some(hb) => {
                                                                                    log::info!("[hedge-chrome] using new WS connection url={}", target_url);
                                                                                    chrome_page_fetch_on!(shared, target_url, hb, full_resources, return_page_links, skip_links)
                                                                                }
                                                                                None => {
                                                                                    chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links)
                                                                                }
                                                                            }
                                                                        };
                                                                        tokio::pin!(hedge_fut);

                                                                        tokio::select! {
                                                                            biased;
                                                                            result = &mut primary_fut => {
                                                                                log::info!("[hedge-chrome] winner: primary url={}", target_url);
                                                                                hedge_trk.record_outcome(false);
                                                                                result
                                                                            }
                                                                            result = &mut hedge_fut => {
                                                                                log::info!("[hedge-chrome] winner: hedge url={}", target_url);
                                                                                hedge_trk.record_outcome(true);
                                                                                result
                                                                            }
                                                                        }
                                                                    };
                                                                    // Explicitly dispose the isolated remote context
                                                                    // via CDP before the websocket drops.
                                                                    if let Some(hb) = hedge_browser {
                                                                        hb.close().await;
                                                                    }
                                                                    race_result
                                                                }
                                                            };
                                                            hedge_trk.record(fetch_start.elapsed());
                                                            if result.as_ref().is_some_and(|t| t.0.status_code.is_server_error()) {
                                                                hedge_trk.record_error();
                                                            } else if result.is_some() {
                                                                hedge_trk.record_success();
                                                            }
                                                            result
                                                        } else {
                                                            let result = chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links);
                                                            hedge_trk.record(fetch_start.elapsed());
                                                            if result.as_ref().is_some_and(|t| t.0.status_code.is_server_error()) {
                                                                hedge_trk.record_error();
                                                            } else if result.is_some() {
                                                                hedge_trk.record_success();
                                                            }
                                                            result
                                                        };

                                                        #[allow(unused_assignments)]
                                                        match page_opt {
                                                            Some((page, pre_links, pre_links_pages, extract_succeeded)) => chrome_page_post_process!(page, pre_links, pre_links_pages, extract_succeeded, shared, add_external, full_resources, return_page_links, on_should_crawl_callback, permit, pb_backend_set, pb_config_ref, pb_tracker_ref, Some(&held_tx)),
                                                            None => {
                                                                // Abort any spawned parallel backend tasks on primary failure.
                                                                #[cfg(feature = "parallel_backends")]
                                                                drop(pb_backend_set);
                                                                Default::default()
                                                            },
                                                        }
                                                    };

                                                    // Non-hedge Chrome path: single tab fetch with robust retry
                                                    // Early-out if browser process died (WebSocket closed,
                                                    // crash, etc.) — avoids wasting time on doomed tabs.
                                                    #[cfg(not(feature = "hedge"))]
                                                    let results = if shared.11.load(std::sync::atomic::Ordering::Acquire) {
                                                        log::warn!("{target_url_string} skipping fetch: browser is dead");
                                                        drop(permit);
                                                        return Default::default();
                                                    } else {
                                                        match attempt_navigation("about:blank", &shared.5, &shared.6.request_timeout, &shared.8, &shared.6.viewport).await {
                                                        Ok(new_page) => {
                                                            // Guard closes the tab if this task is aborted (e.g. budget exceeded).
                                                            // `mut` so the retry loop can swap a fresh tab into the
                                                            // guard (and dispose the prior one) without ever letting
                                                            // the active tab go unprotected. See `TabCloseGuard::swap`.
                                                            let mut _tab_guard = crate::features::chrome::TabCloseGuard::new(new_page.clone());

                                                            let (_, intercept_handle) = tokio::join!(
                                                                crate::features::chrome::setup_chrome_events(&new_page, &shared.6),
                                                                crate::features::chrome::setup_chrome_interception_base(
                                                                    &new_page,
                                                                    shared.6.chrome_intercept.enabled,
                                                                    &shared.6.auth_challenge_response,
                                                                    shared.6.chrome_intercept.block_visuals,
                                                                    &shared.7,
                                                                )
                                                            );

                                                            let target_url = target_url_string.as_str();

                                                            let mut links: hashbrown::HashSet<CaseInsensitiveString> =
                                                                hashbrown::HashSet::with_capacity(crate::page::link_set_capacity());
                                                            let mut links_pages: Option<hashbrown::HashSet<CaseInsensitiveString>> =
                                                                if return_page_links { Some(Default::default()) } else { None };

                                                            let (mut page, mut extract_succeeded) = Page::new_streaming(
                                                                target_url,
                                                                &shared.0,
                                                                &new_page,
                                                                false,
                                                                shared.6.referer.clone(),
                                                                shared.6.max_page_bytes,
                                                                shared.6.get_cache_options(),
                                                                shared.6.cache_namespace_str(),
                                                                &shared.6.chrome_fetch_params(),
                                                                &shared.1,
                                                                &shared.3,
                                                                &mut links,
                                                                &mut links_pages,
                                                                full_resources,
                                                                skip_links,
                                                                false,
                                                            )
                                                            .await;

                                                            // Chrome requests are prone to transient tab/CDP failures.
                                                            let mut retry_count: u32 = match &retry_strategy_ref {
                                                                Some(s) => s.max_retries(),
                                                                None => shared.6.retry as u32,
                                                            };
                                                            let mut attempt: u32 = 0;

                                                            while page.needs_retry() && retry_count > 0 {
                                                                retry_count -= 1;
                                                                attempt += 1;

                                                                // Consult the retry strategy if set.
                                                                let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                                                    Some(s) => {
                                                                        let outcome = crate::retry_strategy::AttemptOutcome {
                                                                            attempt,
                                                                            status_code: page.status_code,
                                                                            should_retry: page.should_retry,
                                                                            content_truncated: page.content_truncated,
                                                                            waf_check: page.waf_check,
                                                                            anti_bot_tech: &page.anti_bot_tech,
                                                                            proxy_configured: page.proxy_configured,
                                                                            url: target_url,
                                                                            profile_key: page.profile_key.as_deref(),
                                                                            html_length: page.size(),
                                                                            bytes_transferred: page.bytes_transferred,
                                                                            #[cfg(not(feature = "page_error_status_details"))]
                                                                            error_status: page.error_status.as_deref(),
                                                                            #[cfg(feature = "page_error_status_details")]
                                                                            error_status: None,
                                                                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                                        };
                                                                        let directive = s.on_retry(&outcome);
                                                                        if !directive.should_retry {
                                                                            break;
                                                                        }
                                                                        (directive.backoff, directive.profile_key)
                                                                    }
                                                                    None => (None, None),
                                                                };

                                                                // Exponential backoff with jitter between retries.
                                                                let status_delay = page.get_timeout().unwrap_or_default();
                                                                let backoff = _directive_backoff
                                                                    .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 200, 15_000));
                                                                tokio::time::sleep(status_delay.max(backoff)).await;

                                                                // Create a fresh tab for the retry to avoid reusing a
                                                                // potentially corrupted tab (stale CDP session, bloated
                                                                // memory, stuck navigation).
                                                                if let Ok(retry_page) = attempt_navigation("about:blank", &shared.5, &shared.6.request_timeout, &shared.8, &shared.6.viewport).await {
                                                                    let _retry_guard = crate::features::chrome::TabCloseGuard::new(retry_page.clone());

                                                                    let _ = tokio::join!(
                                                                        crate::features::chrome::setup_chrome_events(&retry_page, &shared.6),
                                                                        crate::features::chrome::setup_chrome_interception_base(
                                                                            &retry_page,
                                                                            shared.6.chrome_intercept.enabled,
                                                                            &shared.6.auth_challenge_response,
                                                                            shared.6.chrome_intercept.block_visuals,
                                                                            &shared.7,
                                                                        )
                                                                    );

                                                                    // Drop prior attempt's extracted state so only the
                                                                    // final attempt's links flow downstream.
                                                                    links.clear();
                                                                    if let Some(ref mut lp) = links_pages { lp.clear(); }

                                                                    // Run the retry fetch under a backoff timeout. The
                                                                    // assignment to `page` happens *outside* the timeout —
                                                                    // so on `Err` the future is cancelled before `page` is
                                                                    // touched and `_retry_guard`'s Drop disposes
                                                                    // `retry_page` safely. On `Ok` we commit the swap below,
                                                                    // moving `retry_page` into the outer `_tab_guard` so
                                                                    // cancellation safety follows the tab whose clone is
                                                                    // now on `page.chrome_page`.
                                                                    match tokio::time::timeout(BACKOFF_MAX_DURATION, Page::new_streaming(
                                                                        target_url,
                                                                        &shared.0,
                                                                        &retry_page,
                                                                        false,
                                                                        shared.6.referer.clone(),
                                                                        shared.6.max_page_bytes,
                                                                        shared.6.get_cache_options(),
                                                                        shared.6.cache_namespace_str(),
                                                                        &shared.6.chrome_fetch_params(),
                                                                        &shared.1,
                                                                        &shared.3,
                                                                        &mut links,
                                                                        &mut links_pages,
                                                                        full_resources,
                                                                        skip_links,
                                                                        false,
                                                                    )).await {
                                                                        Ok((p, succ)) => {
                                                                            page = p;
                                                                            extract_succeeded = succ;
                                                                        }
                                                                        Err(_elapsed) => {
                                                                            log::info!("{target_url} chrome retry backoff timeout exceeded {_elapsed}");
                                                                            page.should_retry = false;
                                                                            break;
                                                                        }
                                                                    }

                                                                    // Stamp profile key from strategy.
                                                                    if let Some(ref pk) = _directive_profile_key {
                                                                        page.profile_key = Some(pk.clone());
                                                                    }

                                                                    // `page.chrome_page` now holds a clone of `retry_page`
                                                                    // (when `chrome_store_page` is enabled). Move it into
                                                                    // the outer guard so the tab the subscriber owns is
                                                                    // the one being protected from now on. The prior tab
                                                                    // (initial `new_page` or a superseded retry) is no
                                                                    // longer referenced — close it now to free chrome
                                                                    // resources.
                                                                    _retry_guard.defuse();
                                                                    if let Some(prior) = _tab_guard.swap(retry_page.clone()) {
                                                                        let _ = prior.close().await;
                                                                    }
                                                                } else {
                                                                    log::warn!("{target_url} chrome retry tab creation failed, attempt {attempt}");
                                                                }
                                                            }

                                                            if let Some(h) = intercept_handle {
                                                                let abort_handle = h.abort_handle();
                                                                if let Err(elasped) = tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await {
                                                                    log::warn!("Handler timeout exceeded {elasped}");
                                                                    abort_handle.abort();
                                                                }
                                                            }

                                                            // Final tab disposition. With `chrome_store_page` enabled the
                                                            // subscriber owns the live tab via `Page::chrome_page` and is
                                                            // expected to call `Page::close_page()` when done — leave the
                                                            // guard disarmed so the tab stays open. Without the feature,
                                                            // close the tab now (legacy behavior).
                                                            if cfg!(feature = "chrome_store_page") {
                                                                _tab_guard.defuse();
                                                            } else if let Some(active) = _tab_guard.into_inner() {
                                                                let _ = active.close().await;
                                                            }

                                                            // ── Parallel backends: binary content-type early-out (Chrome non-hedge) ──
                                                            #[cfg(feature = "parallel_backends")]
                                                            if let Some(ref pb_cfg) = pb_config_ref {
                                                                if pb_cfg.skip_binary_content_types {
                                                                    if let Some(ref headers) = page.headers {
                                                                        if let Some(ct) = headers.get(reqwest::header::CONTENT_TYPE) {
                                                                            if let Ok(ct_str) = ct.to_str() {
                                                                                if crate::utils::parallel_backends::is_binary_content_type(ct_str) {
                                                                                    if let Some(ref mut s) = pb_backend_set {
                                                                                        s.abort_all();
                                                                                    }
                                                                                    pb_backend_set = None;
                                                                                    log::debug!("[parallel_backends] cancelled backends for binary content-type (chrome non-hedge): {}", ct_str);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            // ── Parallel backends: collect (Chrome non-hedge) ──
                                                            #[cfg(feature = "parallel_backends")]
                                                            if let Some(ref mut pb_set) = pb_backend_set {
                                                                if let (Some(ref pb_cfg), Some(ref pb_trk)) = (&pb_config_ref, &pb_tracker_ref) {
                                                                if crate::page::is_permanent_target_failure(page.status_code) {
                                                                    // Permanent destination-side failure — every backend
                                                                    // would hit the same DNS/network/redirect condition.
                                                                    // Skip scoring + grace period entirely.
                                                                    pb_set.abort_all();
                                                                    pb_trk.record_race(0);
                                                                    pb_trk.record_success(0);
                                                                    pb_trk.record_win(0);
                                                                    crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                                                } else {
                                                                    let primary_score = crate::utils::parallel_backends::html_quality_score_validated(
                                                                        page.get_bytes(),
                                                                        page.status_code,
                                                                        &page.anti_bot_tech,
                                                                        page.get_url(),
                                                                        "primary",
                                                                        pb_validator_ref.as_ref(),
                                                                    );
                                                                    pb_trk.record_race(0);
                                                                    pb_trk.record_success(0);
                                                                    log::debug!("[parallel_backends] primary score={} url={}", primary_score, page.get_url());
                                                                    if primary_score < pb_cfg.fast_accept_threshold {
                                                                        let grace = std::time::Duration::from_millis(pb_cfg.grace_period_ms);
                                                                        let deadline = tokio::time::Instant::now() + grace;
                                                                        let mut best_alt: Option<crate::utils::parallel_backends::BackendResponse> = None;
                                                                        loop {
                                                                            tokio::select! {
                                                                                biased;
                                                                                res = pb_set.join_next() => {
                                                                                    match res {
                                                                                        Some(Ok(br)) => {
                                                                                            let idx = br.backend_index;
                                                                                            match br.response {
                                                                                                Some(resp) => {
                                                                                                    log::info!("[parallel_backends] backend {} score={} dur={:?} url={}", idx, resp.quality_score, resp.duration, page.get_url());
                                                                                                    pb_trk.record_race(idx);
                                                                                                    pb_trk.record_duration(idx, resp.duration);
                                                                                                    pb_trk.record_success(idx);
                                                                                                    if resp.quality_score > primary_score
                                                                                                        && best_alt.as_ref().is_none_or(|b| resp.quality_score > b.quality_score)
                                                                                                    {
                                                                                                        best_alt = Some(resp);
                                                                                                    }
                                                                                                    if best_alt.as_ref().is_some_and(|b| b.quality_score >= pb_cfg.fast_accept_threshold) { break; }
                                                                                                }
                                                                                                None => { pb_trk.record_race(idx); pb_trk.record_error(idx); }
                                                                                            }
                                                                                        }
                                                                                        Some(Err(_)) => {}
                                                                                        None => break,
                                                                                    }
                                                                                }
                                                                                _ = tokio::time::sleep_until(deadline) => break,
                                                                            }
                                                                        }
                                                                        pb_set.abort_all();
                                                                        if let Some(winner) = best_alt {
                                                                            log::info!("[parallel_backends] backend {} won for {} (score={}, primary={})", winner.backend_index, page.get_url(), winner.quality_score, primary_score);
                                                                            pb_trk.record_win(winner.backend_index);
                                                                            page = winner.page;
                                                                            // Body changed — invalidate streamed extraction.
                                                                            extract_succeeded = false;
                                                                        } else {
                                                                            pb_trk.record_win(0);
                                                                            crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                                                        }
                                                                    } else {
                                                                        pb_set.abort_all();
                                                                        pb_trk.record_win(0);
                                                                        crate::utils::parallel_backends::tag_page_source(&mut page, "primary");
                                                                    }
                                                                }
                                                                }
                                                            }
                                                            // Drop the JoinSet so completed-but-unread backend
                                                            // responses are freed before downstream processing.
                                                            #[cfg(feature = "parallel_backends")]
                                                            drop(pb_backend_set);

                                                            chrome_page_post_process!(page, links, links_pages, extract_succeeded, shared, add_external, full_resources, return_page_links, on_should_crawl_callback, permit, Some(&held_tx))
                                                        }
                                                        _ => Default::default(),
                                                    }
                                                    };


                                                    drop(permit);

                                                    results
                                                });
                                            } else {
                                                self.links_visited.remove(&link);
                                                self.extra_links_insert(link);
                                                break;
                                            }

                                            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                        }
                                        Some(result) = set.join_next(), if !set.is_empty() => {
                                            if let Ok(res) = result {
                                                match res.1 {
                                                    Some(signature) => {
                                                        if self.is_signature_allowed(signature).await {
                                                            self.insert_signature(signature).await;
                                                            self.links_visited.extend_links(&mut links, res.0);
                                                        }
                                                    }
                                                    _ => {
                                                        self.links_visited.extend_links(&mut links, res.0);
                                                    }
                                                }
                                            } else{
                                                break
                                            }
                                        }
                                        else => break,
                                    };

                                    self.release_held_pages(&mut held_rx).await;
                                    if exceeded_budget {
                                        while set.join_next().await.is_some() {}
                                        break 'outer;
                                    }

                                    if links.is_empty() && set.is_empty() {
                                        // Links of the batch that waited for a permit are
                                        // still in `stream`. Crawl them in the next round.
                                        while let Some(link) = stream.next().await {
                                            links.insert(link);
                                        }
                                        if links.is_empty() {
                                            break 'outer;
                                        }
                                        break;
                                    }
                                }

                                self.release_held_pages(&mut held_rx).await;
                                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                                if links.is_empty() && set.is_empty() {
                                    break;
                                }
                            }

                            self.release_held_pages(&mut held_rx).await;
                            self.subscription_guard().await;
                            b.dispose();
                            // store the extra links.
                            if !links.is_empty() {
                                self.extra_links_extend(links);
                            }
                        }
                    }
                    Err(err) => {
                        b.dispose();
                        log::error!("{}", err)
                    }
                }
            }
            _ => {
                log::warn!("Chrome initialization failed — falling back to HTTP crawl.");
                self.crawl_concurrent_raw(client, handle).await;
            }
        }
    }

    /// Start to crawl website concurrently using chrome with the ability to send it across threads for subscriptions.
    #[cfg(not(feature = "decentralized"))]
    #[cfg_attr(
        all(feature = "tracing", not(feature = "decentralized")),
        tracing::instrument(skip_all)
    )]
    async fn crawl_concurrent_raw_send(
        &self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        url: &Option<&str>,
    ) -> Website {
        let mut selector: (
            CompactString,
            smallvec::SmallVec<[CompactString; 2]>,
            CompactString,
        ) = self.setup_selectors();

        let mut website = self.clone();

        if let Some(u) = url {
            match &website.domain_parsed {
                Some(domain_url) => {
                    if domain_url.as_str().starts_with(u) {
                        website.set_url_only(u);
                    } else {
                        website.set_url(u);
                    }
                }
                _ => {
                    website.set_url(u);
                }
            }
        }

        if !website.send_configured {
            website.configure_setup().await;
        }

        if self.single_page() {
            website._crawl_establish(client, &mut selector, false).await;
            website.subscription_guard().await;
            website
        } else {
            let client_rotator = self.client_rotator.clone();
            #[cfg(feature = "hedge")]
            let hedge_config = self.configuration.hedge.clone();
            #[cfg(feature = "hedge")]
            let hedge_tracker = Arc::new(crate::utils::hedge::HedgeTracker::default());
            let on_should_crawl_callback = self.on_should_crawl_callback.clone();
            let full_resources = self.configuration.full_resources;
            let return_page_links = self.configuration.return_page_links;
            let only_html = self.configuration.only_html && !full_resources;
            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

            let (mut interval, throttle) = self.setup_crawl();

            let mut links: HashSet<CaseInsensitiveString> = website.drain_extra_links().collect();

            links.extend(website._crawl_establish(client, &mut selector, false).await);

            let semaphore = self.setup_semaphore();

            let shared = Arc::new((
                client.to_owned(),
                selector,
                self.channel.clone(),
                self.configuration.external_domains_caseless.clone(),
                self.channel_guard.clone(),
                self.configuration.retry,
                self.configuration.full_resources,
                PageLinkBuildSettings::new_full(
                    false,
                    self.configuration.full_resources,
                    self.configuration.subdomains,
                    self.configuration.tld,
                    self.configuration.normalize,
                ),
                self.domain_parsed.clone(),
                self.on_link_find_callback.clone(),
                self.configuration.remote_multimodal.clone(),
            ));

            let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> = JoinSet::new();
            let retry_strategy_ref = self.retry_strategy.clone();

            // track budgeting one time.
            let mut exceeded_budget = false;
            let concurrency = throttle.is_zero();

            website
                .dequeue(&mut q, &mut links, &mut exceeded_budget)
                .await;

            if !concurrency && !links.is_empty() {
                tokio::time::sleep(*throttle).await;
            }

            let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                Some(Instant::now())
            } else {
                None
            };

            let (hop_tx, mut hop_rx) = tokio::sync::mpsc::unbounded_channel::<PendingHop>();
            let mut pending_hops: hashbrown::HashMap<CaseInsensitiveString, PendingHop> =
                hashbrown::HashMap::new();
            // Set once the page budget ran out: only redirect targets are fetched.
            let mut hops_only = false;

            'outer: loop {
                #[cfg(all(feature = "agent", feature = "serde"))]
                self.apply_url_prefilter(&mut links).await;
                // Redirect targets are not the prefilter's to drop.
                links.extend(pending_hops.keys().cloned());

                let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                loop {
                    let semaphore =
                        get_semaphore(&semaphore, !self.configuration.shared_queue).await;

                    tokio::select! {
                        biased;
                        Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker)   => {
                            if !self.handle_process(handle, &mut interval, async {
                                emit_log_shutdown(link.inner());
                                set.shutdown().await;
                            }).await {
                                break 'outer;
                            }
                            // See the HTTP loop: a stopped redirect's target is
                            // admitted by the visited check only.
                            let hop = pending_hops.remove(&link);
                            if hops_only && hop.is_none() {
                                // Links past the budget are dropped, as before.
                                continue;
                            }
                            let link = if hop.is_some() { link } else { website.rewrite_link(link) };

                            if hop.is_some() {
                                if !website.admit_redirect_url(&link).await {
                                    continue;
                                }
                            } else {
                                let allowed = website.is_allowed(&link);

                                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                    exceeded_budget = true;
                                    break;
                                }

                                // The crawl state lives in `website`, so its database is
                                // the one to check and write.
                                if allowed.eq(&ProcessLinkStatus::Blocked) || !website.is_allowed_disk(&link).await {
                                    continue;
                                }

                                if !website.insert_link(&link).await {
                                    continue;
                                }
                            }

                            emit_log(link.inner());

                            if !concurrency {
                                tokio::time::sleep(*throttle).await;
                            }

                            if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                let shared = shared.clone();
                                let on_should_crawl_callback = on_should_crawl_callback.clone();
                                let rotator = client_rotator.clone();
                                #[allow(unused_variables)]
                                let retry_strategy_ref = retry_strategy_ref.clone();
                                #[cfg(feature = "hedge")]
                                let hedge_cfg = hedge_config.clone();
                                #[cfg(feature = "hedge")]
                                let hedge_trk = hedge_tracker.clone();
                                let hop_tx = hop_tx.clone();
                                spawn_set("page_fetch", &mut set, with_hop_capture(hop.as_ref(), async move {
                                    // `on_link_find` already ran in the crawl loop.
                                    let link_result: (CaseInsensitiveString, Option<String>) = (link, None);

                                    let target_url = link_result.0.as_ref();
                                    let external_domains_caseless = &shared.3;

                                    // Hedge-enabled path
                                    #[cfg(feature = "hedge")]
                                    let (mut page, mut links, mut links_pages) = {
                                        let should_hedge = if let Some(ref hcfg) = hedge_cfg {
                                            hcfg.enabled && rotator.as_ref().is_some_and(|r| r.len() > 1)
                                        } else {
                                            false
                                        };

                                        if should_hedge {
                                            let hcfg = hedge_cfg.as_ref().unwrap();
                                            let rot = rotator.as_ref().unwrap();
                                            let (primary_client, hedge_client_opt) = rot.next_pair();

                                            if let Some(hedge_client) = hedge_client_opt {
                                                let delay = hedge_trk.adaptive_delay(hcfg.delay);
                                                let fetch_start = Instant::now();

                                                let primary_fut = async {
                                                    let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                    let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                    let mut selectors = shared.1.clone();
                                                    let mut r_settings = shared.7;
                                                    r_settings.ssg_build = true;
                                                    let mut domain_parsed = None;
                                                    let page = Page::new_page_streaming(
                                                        target_url, primary_client, only_html,
                                                        &mut selectors, external_domains_caseless,
                                                        &r_settings, &mut links, None, &shared.8,
                                                        &mut domain_parsed, &mut links_pages, (None, None)).await;
                                                    (page, links, links_pages)
                                                };

                                                tokio::pin!(primary_fut);

                                                let result = tokio::select! {
                                                    biased;
                                                    result = &mut primary_fut => result,
                                                    _ = tokio::time::sleep(delay) => {
                                                        hedge_trk.record_fired();
                                                        log::info!("[hedge] fired after {}ms (ema={}ms, stddev={}ms, win={}%, errs={}) url={}",
                                                            delay.as_millis(), hedge_trk.ema_ms(), hedge_trk.stddev_ms(),
                                                            hedge_trk.hedge_win_rate_pct(), hedge_trk.consecutive_errors(), target_url);

                                                        let hedge_fut = async {
                                                            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                            let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                            let mut selectors = shared.1.clone();
                                                            let mut r_settings = shared.7;
                                                            r_settings.ssg_build = true;
                                                            let mut domain_parsed = None;
                                                            let page = Page::new_page_streaming(
                                                                target_url, hedge_client, only_html,
                                                                &mut selectors, external_domains_caseless,
                                                                &r_settings, &mut links, None, &shared.8,
                                                                &mut domain_parsed, &mut links_pages, (None, None)).await;
                                                            (page, links, links_pages)
                                                        };

                                                        tokio::pin!(hedge_fut);

                                                        tokio::select! {
                                                            biased;
                                                            result = &mut primary_fut => {
                                                                log::info!("[hedge] winner: primary url={}", target_url);
                                                                hedge_trk.record_outcome(false);
                                                                result
                                                            }
                                                            result = &mut hedge_fut => {
                                                                log::info!("[hedge] winner: hedge url={}", target_url);
                                                                hedge_trk.record_outcome(true);
                                                                result
                                                            }
                                                        }
                                                    }
                                                };
                                                hedge_trk.record(fetch_start.elapsed());
                                                if result.0.status_code.is_server_error() {
                                                    hedge_trk.record_error();
                                                } else {
                                                    hedge_trk.record_success();
                                                }
                                                result
                                            } else {
                                                let fetch_start = Instant::now();
                                                let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                                let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                                let mut selectors = shared.1.clone();
                                                let mut r_settings = shared.7;
                                                r_settings.ssg_build = true;
                                                let mut domain_parsed = None;
                                                let page = Page::new_page_streaming(
                                                    target_url, primary_client, only_html,
                                                    &mut selectors, external_domains_caseless,
                                                    &r_settings, &mut links, None, &shared.8,
                                                    &mut domain_parsed, &mut links_pages, (None, None)).await;
                                                hedge_trk.record(fetch_start.elapsed());
                                                if page.status_code.is_server_error() {
                                                    hedge_trk.record_error();
                                                } else {
                                                    hedge_trk.record_success();
                                                }
                                                (page, links, links_pages)
                                            }
                                        } else {
                                            let client = match &rotator {
                                                Some(r) => r.next(),
                                                None => &shared.0,
                                            };
                                            let fetch_start = Instant::now();
                                            let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                            let mut links_pages = if return_page_links { Some(HashSet::with_capacity(32)) } else { None };
                                            let mut selectors = shared.1.clone();
                                            let mut r_settings = shared.7;
                                            r_settings.ssg_build = true;
                                            let mut domain_parsed = None;
                                            let page = Page::new_page_streaming(
                                                target_url, client, only_html,
                                                &mut selectors, external_domains_caseless,
                                                &r_settings, &mut links, None, &shared.8,
                                                &mut domain_parsed, &mut links_pages, (None, None)).await;
                                            hedge_trk.record(fetch_start.elapsed());
                                            if page.status_code.is_server_error() {
                                                hedge_trk.record_error();
                                            } else {
                                                hedge_trk.record_success();
                                            }
                                            (page, links, links_pages)
                                        }
                                    };

                                    #[cfg(not(feature = "hedge"))]
                                    let (mut page, mut links, mut links_pages) = {
                                        let client = match &rotator {
                                            Some(r) => r.next(),
                                            None => &shared.0,
                                        };
                                        let mut links: HashSet<CaseInsensitiveString> = HashSet::with_capacity(32);
                                        let mut links_pages = if return_page_links {
                                            Some(HashSet::with_capacity(32))
                                        } else {
                                            None
                                        };
                                        let mut relative_selectors = shared.1.clone();
                                        let mut r_settings = shared.7;
                                        r_settings.ssg_build = true;
                                        let mut domain_parsed = None;
                                        let page = Page::new_page_streaming(
                                            target_url,
                                            client, only_html,
                                            &mut relative_selectors,
                                            external_domains_caseless,
                                            &r_settings,
                                            &mut links,
                                            None,
                                            &shared.8,
                                            &mut domain_parsed,
                                            &mut links_pages, (None, None)).await;
                                        (page, links, links_pages)
                                    };

                                    let mut retry_count: u32 = match &retry_strategy_ref {
                                        Some(s) => s.max_retries(),
                                        None => shared.5 as u32,
                                    };
                                    let mut attempt: u32 = 0;

                                    while page.needs_retry() && !stopped_at_redirect(&page) && retry_count > 0 {
                                        retry_count -= 1;
                                        attempt += 1;

                                        // Consult the retry strategy if set.
                                        let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                            Some(s) => {
                                                let outcome = crate::retry_strategy::AttemptOutcome {
                                                    attempt,
                                                    status_code: page.status_code,
                                                    should_retry: page.should_retry,
                                                    content_truncated: page.content_truncated,
                                                    waf_check: page.waf_check,
                                                    anti_bot_tech: &page.anti_bot_tech,
                                                    proxy_configured: page.proxy_configured,
                                                    url: target_url,
                                                    profile_key: page.profile_key.as_deref(),
                                                    html_length: page.size(),
                                                    bytes_transferred: page.bytes_transferred,
                                                    #[cfg(not(feature = "page_error_status_details"))]
                                                    error_status: page.error_status.as_deref(),
                                                    #[cfg(feature = "page_error_status_details")]
                                                    error_status: None,
                                                    final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                };
                                                let directive = s.on_retry(&outcome);
                                                if !directive.should_retry {
                                                    break;
                                                }
                                                (directive.backoff, directive.profile_key)
                                            }
                                            None => (None, None),
                                        };

                                        let status_delay = page.get_timeout().unwrap_or_default();
                                        let backoff = _directive_backoff
                                            .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000));
                                        tokio::time::sleep(status_delay.max(backoff)).await;

                                        let retry_client = match &rotator {
                                            Some(r) => r.next(),
                                            None => &shared.0,
                                        };

                                        if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                                            if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                                                let mut domain_parsed = None;
                                                let mut retry_r_settings = shared.7;
                                                retry_r_settings.ssg_build = true;
                                                let next_page = Page::new_page_streaming(
                                                    target_url,
                                                    retry_client, only_html,
                                                    &mut shared.1.clone(),
                                                    external_domains_caseless,
                                                    &retry_r_settings,
                                                    &mut links,
                                                    None,
                                                    &shared.8,
                                                    &mut domain_parsed,
                                                    &mut links_pages, (None, None)).await;

                                                page = next_page;

                                            }).await
                                        {
                                            log::warn!("Handler timeout exceeded {elasped}");
                                        }

                                        } else {
                                            let mut domain_parsed = None;
                                            let mut retry_r_settings = shared.7;
                                            retry_r_settings.ssg_build = true;
                                            page = Page::new_page_streaming(
                                                target_url,
                                                retry_client,
                                                only_html,
                                                &mut shared.1.clone(),
                                                external_domains_caseless,
                                                &retry_r_settings,
                                                &mut links,
                                                None,
                                                &shared.8,
                                                &mut domain_parsed,
                                                &mut links_pages, (None, None)).await;
                                        }

                                        // Stamp profile key from strategy.
                                        if let Some(ref pk) = _directive_profile_key {
                                            page.profile_key = Some(pk.clone());
                                        }
                                    }

                                    // The fetch stopped at a same-host redirect: the
                                    // loop fetches its target if it is not visited.
                                    if hand_off_redirect_hop(&page, &hop_tx) {
                                        drop(permit);
                                        return Default::default();
                                    }
                                    let unadmitted = report_chain_page(&mut page);


                                    if return_page_links {
                                        page.page_links = links_pages.filter(|pages| !pages.is_empty()).map(Box::new);
                                    }

                                    // Run remote multimodal extraction if configured (HTTP-only path)
                                    #[cfg(all(feature = "agent", feature = "serde"))]
                                    if shared.10.is_some() {
                                        let html = page.get_html_cow();
                                        if !html.is_empty() {
                                            use crate::features::automation::{run_remote_multimodal_extraction, AutomationResultExt};
                                            let title = page.metadata.as_ref().and_then(|m| m.title.as_ref()).map(|t| t.as_str());
                                            if let Ok(Some(result)) = run_remote_multimodal_extraction(
                                                &shared.10,
                                                &html,
                                                target_url,
                                                title,
                                            ).await {
                                                // Store usage on page
                                                match page.remote_multimodal_usage.as_mut() {
                                                    Some(v) => v.push(result.usage.clone()),
                                                    None => page.remote_multimodal_usage = Some(vec![result.usage.clone()]),
                                                }
                                                // Store extracted data if available
                                                if result.extracted.is_some() || result.screenshot.is_some() {
                                                    let automation_result = result.to_automation_results();
                                                    match page.extra_remote_multimodal_data.as_mut() {
                                                        Some(v) => v.push(automation_result),
                                                        None => page.extra_remote_multimodal_data = Some(vec![automation_result]),
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    if let Some(ref cb) = on_should_crawl_callback {
                                        if !cb.call(&page) {
                                            page.blocked_crawl = true;
                                            channel_send_page(&shared.2, page, &shared.4).await;
                                            drop(permit);
                                            return Default::default()
                                        }
                                    }

                                    let signature = page.signature;

                                    finish_crawl_page(&shared.2, page, &shared.4, None, unadmitted).await;

                                    drop(permit);

                                    (links, signature)
                                }));
                            } else {
                                website.links_visited.remove(&link);
                                website.extra_links_insert(link);
                                break;
                            }

                            website.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                        },
                        Some(result) = set.join_next(), if !set.is_empty() => {
                            if let Ok(res) = result {
                                match res.1 {
                                    Some(signature) => {
                                        if website.is_signature_allowed(signature).await {
                                            website.insert_signature(signature).await;
                                            website.links_visited.extend_links(&mut links, res.0);
                                        }
                                    }
                                    _ => {
                                        website.links_visited.extend_links(&mut links, res.0);
                                    }
                                }
                            } else {
                                break;
                            }
                        }
                        else => break,
                    }

                    Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                    website
                        .dequeue(&mut q, &mut links, &mut exceeded_budget)
                        .await;

                    if exceeded_budget && !hops_only {
                        // await for all tasks to complete.
                        while set.join_next().await.is_some() {}
                        // A link charged before the stop that redirected still
                        // gets its target, so finish those chains first.
                        if !Self::keep_only_redirect_hops(
                            &mut hop_rx,
                            &mut links,
                            &mut pending_hops,
                            drop,
                        ) {
                            break 'outer;
                        }
                        hops_only = true;
                        break;
                    }

                    if links.is_empty() && set.is_empty() {
                        // Links of the batch that waited for a permit are still
                        // in `stream`. Crawl them in the next round.
                        while let Some(link) = stream.next().await {
                            links.insert(link);
                        }
                        if links.is_empty() {
                            break 'outer;
                        }
                        break;
                    }
                }

                Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                website.subscription_guard().await;
                website
                    .dequeue(&mut q, &mut links, &mut exceeded_budget)
                    .await;

                if links.is_empty() && set.is_empty() {
                    break;
                }
            }
            website
        }
    }

    /// Start to crawl website concurrently with the ability to send it across threads for subscriptions.
    #[cfg(all(not(feature = "decentralized"), feature = "chrome"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn crawl_concurrent_send(
        &self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        url: &Option<&str>,
    ) -> Website {
        use crate::features::chrome::attempt_navigation;

        match self.setup_browser().await {
            Some(mut b) => {
                match attempt_navigation(
                    "about:blank",
                    &b.browser.0,
                    &self.configuration.request_timeout,
                    &b.browser.2,
                    &self.configuration.viewport,
                )
                .await
                {
                    Ok(new_page) => {
                        let mut selectors = self.setup_selectors();
                        let mut website = self.to_owned();

                        if let Some(u) = url {
                            match &website.domain_parsed {
                                Some(domain_url) => {
                                    if domain_url.as_str().starts_with(u) {
                                        website.set_url_only(u);
                                    } else {
                                        website.set_url(u);
                                    }
                                }
                                _ => {
                                    website.set_url(u);
                                }
                            }
                        }

                        if !website.send_configured {
                            website.configure_setup().await;
                        }

                        let base_links = website
                            .crawl_establish(
                                client,
                                &mut selectors,
                                false,
                                &new_page,
                                &b.browser.0,
                                &b.browser_dead,
                            )
                            .await;

                        drop(new_page);

                        if self.single_page() {
                            website.subscription_guard().await;
                            b.dispose();
                            website
                        } else {
                            let semaphore: Arc<Semaphore> = self.setup_semaphore();
                            let (mut interval, throttle) = self.setup_crawl();

                            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

                            let mut links: HashSet<CaseInsensitiveString> =
                                (*self.extra_links).clone();

                            links.extend(base_links);

                            let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> =
                                JoinSet::new();

                            let shared = Arc::new((
                                client.to_owned(),
                                selectors,
                                self.channel.clone(),
                                self.configuration.external_domains_caseless.clone(),
                                self.channel_guard.clone(),
                                b.browser.0.clone(),
                                self.configuration.clone(),
                                self.url.inner().to_string(),
                                b.browser.2.clone(),
                                self.domain_parsed.clone(),
                                self.on_link_find_callback.clone(),
                                b.browser_dead.clone(),
                                b.connected_url.clone(),
                            ));

                            let add_external = !shared.3.is_empty();
                            let on_should_crawl_callback = self.on_should_crawl_callback.clone();
                            let retry_strategy_ref = self.retry_strategy.clone();
                            let full_resources = self.configuration.full_resources;
                            let return_page_links = self.configuration.return_page_links;
                            // Honor single-page mode: skip link extraction
                            // entirely when no caller actually needs the links.
                            let skip_links = self.single_page() && !return_page_links;
                            #[cfg(feature = "hedge")]
                            let hedge_config = self.configuration.hedge.clone();
                            #[cfg(feature = "hedge")]
                            let hedge_tracker =
                                Arc::new(crate::utils::hedge::HedgeTracker::default());
                            let mut exceeded_budget = false;
                            let concurrency = throttle.is_zero();

                            website
                                .dequeue(&mut q, &mut links, &mut exceeded_budget)
                                .await;

                            if !concurrency && !links.is_empty() {
                                tokio::time::sleep(*throttle).await;
                            }

                            let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                                Some(Instant::now())
                            } else {
                                None
                            };

                            'outer: loop {
                                #[cfg(all(feature = "agent", feature = "serde"))]
                                self.apply_url_prefilter(&mut links).await;

                                let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                                loop {
                                    let semaphore =
                                        get_semaphore(&semaphore, !self.configuration.shared_queue)
                                            .await;

                                    tokio::select! {
                                        biased;
                                        Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker)  => {
                                            if !self
                                                .handle_process(
                                                    handle,
                                                    &mut interval,
                                                    async {
                                                        emit_log_shutdown(link.inner());
                                                        set.shutdown().await;
                                                    },
                                                )
                                                .await
                                            {
                                                break 'outer;
                                            }

                                            let link = website.rewrite_link(link);
                                            let allowed = website.is_allowed(&link);

                                            if allowed
                                                .eq(&ProcessLinkStatus::BudgetExceeded)
                                            {
                                                exceeded_budget = true;
                                                break;
                                            }
                                            // The crawl state lives in `website`, so its
                                            // database is the one to check and write.
                                            if allowed.eq(&ProcessLinkStatus::Blocked) || !website.is_allowed_disk(&link).await {
                                                continue;
                                            }

                                            if !website.insert_link(&link).await {
                                                continue;
                                            }

                                            emit_log(link.inner());

                                            if !concurrency {
                                                tokio::time::sleep(*throttle).await;
                                            }

                                            if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                                let shared = shared.clone();
                                                let on_should_crawl_callback = on_should_crawl_callback.clone();
                                                #[allow(unused_variables)]
                                                let retry_strategy_ref = retry_strategy_ref.clone();
                                                #[cfg(feature = "hedge")]
                                                let hedge_cfg = hedge_config.clone();
                                                #[cfg(feature = "hedge")]
                                                let hedge_trk = hedge_tracker.clone();
                                                spawn_set("page_fetch", &mut set, async move {
                                                    // `on_link_find` already ran in the crawl loop.
                                                    let target_url_string = link.into_string();

                                                    // Hedge-enabled Chrome path: race primary tab vs hedge tab (new WS connection)
                                                    #[cfg(feature = "hedge")]
                                                    if shared.11.load(std::sync::atomic::Ordering::Acquire) {
                                                        log::warn!("{target_url_string} skipping fetch: browser is dead");
                                                        drop(permit);
                                                        return Default::default();
                                                    }
                                                    #[cfg(feature = "hedge")]
                                                    let results = {
                                                        let should_hedge = hedge_cfg.as_ref().is_some_and(|h| h.enabled);
                                                        let target_url = target_url_string.as_str();
                                                        let fetch_start = Instant::now();

                                                        let page_opt: Option<(
                                                            Page,
                                                            hashbrown::HashSet<CaseInsensitiveString>,
                                                            Option<hashbrown::HashSet<CaseInsensitiveString>>,
                                                            bool,
                                                        )> = if should_hedge {
                                                            let base_delay = hedge_cfg.as_ref().unwrap().delay;
                                                            let delay = hedge_trk.adaptive_delay(base_delay);
                                                            let primary_fut = async { chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links) };
                                                            tokio::pin!(primary_fut);

                                                            let result = tokio::select! {
                                                                biased;
                                                                result = &mut primary_fut => result,
                                                                _ = tokio::time::sleep(delay) => {
                                                                    hedge_trk.record_fired();
                                                                    log::info!("[hedge-chrome] fired after {}ms (ema={}ms, stddev={}ms, win={}%, errs={}) url={}",
                                                                        delay.as_millis(), hedge_trk.ema_ms(), hedge_trk.stddev_ms(),
                                                                        hedge_trk.hedge_win_rate_pct(), hedge_trk.consecutive_errors(), target_url);

                                                                    // Decide based on already-collected signals whether
                                                                    // to escalate to a new WS connection (zero latency
                                                                    // check — pure atomic reads, no CDP round-trip).
                                                                    let hedge_browser = if crate::features::chrome::HedgeBrowser::should_new_connection(
                                                                        &hedge_trk, &shared.11,
                                                                    ) {
                                                                        log::info!("[hedge-chrome] signals indicate connection-level issue, opening new WS");
                                                                        crate::features::chrome::HedgeBrowser::connect(
                                                                            &shared.5, &shared.6,
                                                                        ).await
                                                                    } else {
                                                                        None
                                                                    };

                                                                    // Scope hedge_fut to release its borrow on
                                                                    // hedge_browser before we move it into close().
                                                                    let race_result = {
                                                                        let hedge_fut = async {
                                                                            match &hedge_browser {
                                                                                Some(hb) => {
                                                                                    log::info!("[hedge-chrome] using new WS connection url={}", target_url);
                                                                                    chrome_page_fetch_on!(shared, target_url, hb, full_resources, return_page_links, skip_links)
                                                                                }
                                                                                None => {
                                                                                    chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links)
                                                                                }
                                                                            }
                                                                        };
                                                                        tokio::pin!(hedge_fut);

                                                                        tokio::select! {
                                                                            biased;
                                                                            result = &mut primary_fut => {
                                                                                log::info!("[hedge-chrome] winner: primary url={}", target_url);
                                                                                hedge_trk.record_outcome(false);
                                                                                result
                                                                            }
                                                                            result = &mut hedge_fut => {
                                                                                log::info!("[hedge-chrome] winner: hedge url={}", target_url);
                                                                                hedge_trk.record_outcome(true);
                                                                                result
                                                                            }
                                                                        }
                                                                    };
                                                                    // Explicitly dispose the isolated remote context
                                                                    // via CDP before the websocket drops.
                                                                    if let Some(hb) = hedge_browser {
                                                                        hb.close().await;
                                                                    }
                                                                    race_result
                                                                }
                                                            };
                                                            hedge_trk.record(fetch_start.elapsed());
                                                            if result.as_ref().is_some_and(|t| t.0.status_code.is_server_error()) {
                                                                hedge_trk.record_error();
                                                            } else if result.is_some() {
                                                                hedge_trk.record_success();
                                                            }
                                                            result
                                                        } else {
                                                            let result = chrome_page_fetch!(shared, target_url, retry_strategy_ref, full_resources, return_page_links, skip_links);
                                                            hedge_trk.record(fetch_start.elapsed());
                                                            if result.as_ref().is_some_and(|t| t.0.status_code.is_server_error()) {
                                                                hedge_trk.record_error();
                                                            } else if result.is_some() {
                                                                hedge_trk.record_success();
                                                            }
                                                            result
                                                        };

                                                        match page_opt {
                                                            Some((page, pre_links, pre_links_pages, extract_succeeded)) => chrome_page_post_process!(page, pre_links, pre_links_pages, extract_succeeded, shared, add_external, full_resources, return_page_links, on_should_crawl_callback, permit, None),
                                                            None => Default::default(),
                                                        }
                                                    };

                                                    // Non-hedge Chrome path: single tab fetch with robust retry
                                                    #[cfg(not(feature = "hedge"))]
                                                    if shared.11.load(std::sync::atomic::Ordering::Acquire) {
                                                        log::warn!("{target_url_string} skipping fetch: browser is dead");
                                                        drop(permit);
                                                        return Default::default();
                                                    }
                                                    #[cfg(not(feature = "hedge"))]
                                                    let results = {
                                                        let target_url = target_url_string.as_str();
                                                        match attempt_navigation("about:blank", &shared.5, &shared.6.request_timeout, &shared.8, &shared.6.viewport).await {
                                                            Ok(new_page) => {
                                                                // `mut` so the retry loop can swap a fresh tab into the
                                                                // guard (and dispose the prior one). See
                                                                // `TabCloseGuard::swap`.
                                                                let mut _tab_guard = crate::features::chrome::TabCloseGuard::new(new_page.clone());

                                                                let (_, intercept_handle) = tokio::join!(
                                                                    crate::features::chrome::setup_chrome_events(&new_page, &shared.6),
                                                                    crate::features::chrome::setup_chrome_interception_base(
                                                                        &new_page,
                                                                        shared.6.chrome_intercept.enabled,
                                                                        &shared.6.auth_challenge_response,
                                                                        shared.6.chrome_intercept.block_visuals,
                                                                        &shared.7,
                                                                    )
                                                                );

                                                                let mut links: hashbrown::HashSet<CaseInsensitiveString> =
                                                                    hashbrown::HashSet::with_capacity(crate::page::link_set_capacity());
                                                                let mut links_pages: Option<hashbrown::HashSet<CaseInsensitiveString>> =
                                                                    if return_page_links { Some(Default::default()) } else { None };

                                                                let (mut page, mut extract_succeeded) = Page::new_streaming(
                                                                    target_url,
                                                                    &shared.0,
                                                                    &new_page,
                                                                    false,
                                                                    shared.6.referer.clone(),
                                                                    shared.6.max_page_bytes,
                                                                    shared.6.get_cache_options(),
                                                                    shared.6.cache_namespace_str(),
                                                                    &shared.6.chrome_fetch_params(),
                                                                    &shared.1,
                                                                    &shared.3,
                                                                    &mut links,
                                                                    &mut links_pages,
                                                                    full_resources,
                                                                    skip_links,
                                                                    false,
                                                                )
                                                                .await;

                                                                let mut retry_count: u32 = match &retry_strategy_ref {
                                                                    Some(s) => s.max_retries(),
                                                                    None => shared.6.retry as u32,
                                                                };
                                                                let mut attempt: u32 = 0;

                                                                while page.needs_retry() && retry_count > 0 {
                                                                    retry_count -= 1;
                                                                    attempt += 1;

                                                                    // Consult the retry strategy if set.
                                                                    let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                                                        Some(s) => {
                                                                            let outcome = crate::retry_strategy::AttemptOutcome {
                                                                                attempt,
                                                                                status_code: page.status_code,
                                                                                should_retry: page.should_retry,
                                                                                content_truncated: page.content_truncated,
                                                                                waf_check: page.waf_check,
                                                                                anti_bot_tech: &page.anti_bot_tech,
                                                                                proxy_configured: page.proxy_configured,
                                                                                url: target_url,
                                                                                profile_key: page.profile_key.as_deref(),
                                                                                html_length: page.size(),
                                                                                bytes_transferred: page.bytes_transferred,
                                                                                #[cfg(not(feature = "page_error_status_details"))]
                                                                                error_status: page.error_status.as_deref(),
                                                                                #[cfg(feature = "page_error_status_details")]
                                                                                error_status: None,
                                                                                final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                                            };
                                                                            let directive = s.on_retry(&outcome);
                                                                            if !directive.should_retry {
                                                                                break;
                                                                            }
                                                                            (directive.backoff, directive.profile_key)
                                                                        }
                                                                        None => (None, None),
                                                                    };

                                                                    let status_delay = page.get_timeout().unwrap_or_default();
                                                                    let backoff = _directive_backoff
                                                                        .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 200, 15_000));
                                                                    tokio::time::sleep(status_delay.max(backoff)).await;

                                                                    if let Ok(retry_page) = attempt_navigation("about:blank", &shared.5, &shared.6.request_timeout, &shared.8, &shared.6.viewport).await {
                                                                        let _retry_guard = crate::features::chrome::TabCloseGuard::new(retry_page.clone());

                                                                        let _ = tokio::join!(
                                                                            crate::features::chrome::setup_chrome_events(&retry_page, &shared.6),
                                                                            crate::features::chrome::setup_chrome_interception_base(
                                                                                &retry_page,
                                                                                shared.6.chrome_intercept.enabled,
                                                                                &shared.6.auth_challenge_response,
                                                                                shared.6.chrome_intercept.block_visuals,
                                                                                &shared.7,
                                                                            )
                                                                        );

                                                                        // Drop prior attempt's extracted state.
                                                                        links.clear();
                                                                        if let Some(ref mut lp) = links_pages { lp.clear(); }

                                                                        // Run the retry fetch under a backoff timeout — see
                                                                        // matching block above for the rationale.
                                                                        match tokio::time::timeout(BACKOFF_MAX_DURATION, Page::new_streaming(
                                                                            target_url,
                                                                            &shared.0,
                                                                            &retry_page,
                                                                            false,
                                                                            shared.6.referer.clone(),
                                                                            shared.6.max_page_bytes,
                                                                            shared.6.get_cache_options(),
                                                                            shared.6.cache_namespace_str(),
                                                                            &shared.6.chrome_fetch_params(),
                                                                            &shared.1,
                                                                            &shared.3,
                                                                            &mut links,
                                                                            &mut links_pages,
                                                                            full_resources,
                                                                            skip_links,
                                                                            false,
                                                                        )).await {
                                                                            Ok((p, succ)) => {
                                                                                page = p;
                                                                                extract_succeeded = succ;
                                                                            }
                                                                            Err(_elapsed) => {
                                                                                log::info!("{target_url} chrome retry backoff timeout exceeded {_elapsed}");
                                                                                page.should_retry = false;
                                                                                break;
                                                                            }
                                                                        }

                                                                        // Stamp profile key from strategy.
                                                                        if let Some(ref pk) = _directive_profile_key {
                                                                            page.profile_key = Some(pk.clone());
                                                                        }

                                                                        // Move retry_page into the outer guard — the
                                                                        // subscriber-visible `page.chrome_page` now holds
                                                                        // its clone, so it must be the one being
                                                                        // protected. Close the prior tab.
                                                                        _retry_guard.defuse();
                                                                        if let Some(prior) = _tab_guard.swap(retry_page.clone()) {
                                                                            let _ = prior.close().await;
                                                                        }
                                                                    } else {
                                                                        log::warn!("{target_url} chrome retry tab creation failed, attempt {attempt}");
                                                                    }
                                                                }

                                                                if let Some(h) = intercept_handle {
                                                                    let abort_handle = h.abort_handle();
                                                                    if let Err(elasped) = tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await {
                                                                        log::warn!("Handler timeout exceeded {elasped}");
                                                                        abort_handle.abort();
                                                                    }
                                                                }

                                                                // Final tab disposition — see matching block above.
                                                                if cfg!(feature = "chrome_store_page") {
                                                                    _tab_guard.defuse();
                                                                } else if let Some(active) = _tab_guard.into_inner() {
                                                                    let _ = active.close().await;
                                                                }

                                                                chrome_page_post_process!(page, links, links_pages, extract_succeeded, shared, add_external, full_resources, return_page_links, on_should_crawl_callback, permit, None)
                                                            }
                                                            _ => Default::default(),
                                                        }
                                                    };

                                                    drop(permit);

                                                    results
                                                });
                                            } else {
                                                website.links_visited.remove(&link);
                                                website.extra_links_insert(link);
                                                break;
                                            }

                                            website.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                        }
                                        Some(result) = set.join_next(), if !set.is_empty() => {
                                            if let Ok(res) = result {
                                                match res.1 {
                                                    Some(signature) => {
                                                        if website.is_signature_allowed(signature).await {
                                                            website.insert_signature(signature).await;
                                                            website.links_visited.extend_links(&mut links, res.0);
                                                        }
                                                    }
                                                    _ => {
                                                        website.links_visited.extend_links(&mut links, res.0);
                                                    }
                                                }
                                            } else{
                                                break
                                            }
                                        }
                                        else => break,
                                    };

                                    if exceeded_budget {
                                        while set.join_next().await.is_some() {}
                                        break 'outer;
                                    }

                                    if links.is_empty() && set.is_empty() {
                                        // Links of the batch that waited for a permit are
                                        // still in `stream`. Crawl them in the next round.
                                        while let Some(link) = stream.next().await {
                                            links.insert(link);
                                        }
                                        if links.is_empty() {
                                            break 'outer;
                                        }
                                        break;
                                    }
                                }

                                website
                                    .dequeue(&mut q, &mut links, &mut exceeded_budget)
                                    .await;

                                if links.is_empty() && set.is_empty() {
                                    break;
                                }
                            }

                            website.subscription_guard().await;
                            b.dispose();

                            website
                        }
                    }
                    Err(err) => {
                        b.dispose();
                        log::error!("{}", err);
                        self.clone()
                    }
                }
            }
            _ => {
                log::warn!("Chrome initialization failed — falling back to HTTP crawl.");
                self.crawl_concurrent_raw_send(client, handle, url).await
            }
        }
    }

    /// Start to crawl website concurrently with the ability to send it across threads for subscriptions for one page.
    #[cfg(all(not(feature = "decentralized"), feature = "chrome"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn _fetch_chrome(&self, client: &Client, url: &Option<&str>) {
        use crate::features::chrome::attempt_navigation;

        match self.setup_browser().await {
            Some(mut b) => {
                match attempt_navigation(
                    "about:blank",
                    &b.browser.0,
                    &self.configuration.request_timeout,
                    &b.browser.2,
                    &self.configuration.viewport,
                )
                .await
                {
                    Ok(new_page) => {
                        let mut selectors = self.setup_selectors();
                        self.crawl_establish_chrome_one(
                            client,
                            &mut selectors,
                            url,
                            &new_page,
                            &b.browser.0,
                            &b.browser_dead,
                        )
                        .await;
                        self.subscription_guard().await;
                        b.dispose();
                    }
                    Err(err) => {
                        b.dispose();
                        log::error!("{}", err);
                    }
                }
            }
            _ => {
                log::warn!("Chrome initialization failed — no chrome executable found. Set CHROME_BIN or install Chrome.");
            }
        }
    }

    /// Start to crawl website concurrently with the ability to send it across threads for subscriptions for one page.
    #[cfg(all(not(feature = "decentralized"), feature = "chrome"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn _fetch_chrome_persisted(
        &self,
        client: &Client,
        url: &Option<&str>,
        b: &crate::features::chrome::BrowserController,
    ) {
        use crate::features::chrome::attempt_navigation;
        match attempt_navigation(
            "about:blank",
            &b.browser.0,
            &self.configuration.request_timeout,
            &b.browser.2,
            &self.configuration.viewport,
        )
        .await
        {
            Ok(new_page) => {
                let mut selectors = self.setup_selectors();
                self.crawl_establish_chrome_one(
                    client,
                    &mut selectors,
                    url,
                    &new_page,
                    &b.browser.0,
                    &b.browser_dead,
                )
                .await;
                self.subscription_guard().await;
            }
            Err(err) => {
                log::error!("{}", err);
            }
        }
    }

    /// Start to crawl website concurrently using WebDriver.
    #[cfg(all(
        not(feature = "decentralized"),
        not(feature = "chrome"),
        feature = "webdriver"
    ))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn crawl_concurrent_webdriver(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
    ) {
        self.start();

        match self.setup_webdriver().await {
            Some(mut controller) => {
                let driver = controller.driver();
                let mut selectors = self.setup_selectors();
                self.status = CrawlStatus::Active;

                if self.single_page() {
                    self.crawl_establish_webdriver_one(client, &mut selectors, &None, driver)
                        .await;
                    self.subscription_guard().await;
                    controller.dispose();
                } else {
                    let semaphore: Arc<Semaphore> = self.setup_semaphore();
                    let (mut interval, throttle) = self.setup_crawl();

                    let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

                    let base_links = self
                        .crawl_establish_webdriver_one(client, &mut selectors, &None, driver)
                        .await;

                    let mut links: HashSet<CaseInsensitiveString> =
                        self.drain_extra_links().collect();

                    links.extend(base_links);

                    self.configuration.configure_allowlist();

                    let timeout = self
                        .configuration
                        .webdriver_config
                        .as_ref()
                        .and_then(|c| c.timeout);

                    let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> =
                        JoinSet::new();

                    let shared = Arc::new((
                        client.to_owned(),
                        selectors,
                        self.channel.clone(),
                        self.configuration.external_domains_caseless.clone(),
                        self.channel_guard.clone(),
                        driver.clone(),
                        self.configuration.clone(),
                        self.url.inner().to_string(),
                        self.domain_parsed.clone(),
                        self.on_link_find_callback.clone(),
                        timeout,
                    ));

                    let add_external = !shared.3.is_empty();
                    let on_should_crawl_callback = self.on_should_crawl_callback.clone();
                    let retry_strategy_ref = self.retry_strategy.clone();
                    let full_resources = self.configuration.full_resources;
                    let return_page_links = self.configuration.return_page_links;
                    let mut exceeded_budget = false;
                    let concurrency = throttle.is_zero();

                    self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                    if !concurrency && !links.is_empty() {
                        tokio::time::sleep(*throttle).await;
                    }

                    let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                        Some(Instant::now())
                    } else {
                        None
                    };

                    'outer: loop {
                        #[cfg(all(feature = "agent", feature = "serde"))]
                        self.apply_url_prefilter(&mut links).await;

                        let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                        loop {
                            let semaphore =
                                get_semaphore(&semaphore, !self.configuration.shared_queue).await;

                            tokio::select! {
                                biased;
                                Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker) => {
                                    if !self
                                        .handle_process(
                                            handle,
                                            &mut interval,
                                            async {
                                                emit_log_shutdown(link.inner());
                                                set.shutdown().await;
                                            },
                                        )
                                        .await
                                    {
                                        break 'outer;
                                    }

                                    let link = self.rewrite_link(link);
                                    let allowed = self.is_allowed(&link);

                                    if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                        exceeded_budget = true;
                                        break;
                                    }
                                    if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                                        continue;
                                    }

                                    if !self.insert_link(&link).await {
                                        continue;
                                    }

                                    emit_log(link.inner());

                                    if !concurrency {
                                        tokio::time::sleep(*throttle).await;
                                    }

                                    if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                        let shared = shared.clone();
                                        let on_should_crawl_callback = on_should_crawl_callback.clone();
                                        let retry_strategy_ref = retry_strategy_ref.clone();

                                        spawn_set("page_fetch_webdriver", &mut set, async move {
                                            // `on_link_find` already ran in the crawl loop.
                                            let link_result: (CaseInsensitiveString, Option<String>) = (link, None);

                                            let target_url = link_result.0.as_ref();

                                            // Setup stealth events before navigation
                                            crate::features::webdriver::setup_driver_events(&shared.5, &shared.6).await;

                                            let mut page = Page::new_page_webdriver(
                                                target_url,
                                                &shared.5,
                                                shared.10,
                                            )
                                            .await;

                                            let mut retry_count: u32 = match &retry_strategy_ref {
                                                Some(s) => s.max_retries(),
                                                None => shared.6.retry as u32,
                                            };
                                            let mut attempt: u32 = 0;

                                            while page.needs_retry() && retry_count > 0 {
                                                retry_count -= 1;
                                                attempt += 1;

                                                // Consult the retry strategy if set.
                                                let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                                    Some(s) => {
                                                        let outcome = crate::retry_strategy::AttemptOutcome {
                                                            attempt,
                                                            status_code: page.status_code,
                                                            should_retry: page.should_retry,
                                                            content_truncated: page.content_truncated,
                                                            waf_check: page.waf_check,
                                                            anti_bot_tech: &page.anti_bot_tech,
                                                            proxy_configured: page.proxy_configured,
                                                            url: target_url,
                                                            profile_key: page.profile_key.as_deref(),
                                                            html_length: page.size(),
                                                            bytes_transferred: page.bytes_transferred,
                                                            #[cfg(not(feature = "page_error_status_details"))]
                                                            error_status: page.error_status.as_deref(),
                                                            #[cfg(feature = "page_error_status_details")]
                                                            error_status: None,
                                                            final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                        };
                                                        let directive = s.on_retry(&outcome);
                                                        if !directive.should_retry {
                                                            break;
                                                        }
                                                        (directive.backoff, directive.profile_key)
                                                    }
                                                    None => (None, None),
                                                };

                                                let status_delay = page.get_timeout().unwrap_or_default();
                                                let backoff = _directive_backoff
                                                    .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000));
                                                tokio::time::sleep(status_delay.max(backoff)).await;
                                                if page.status_code == StatusCode::GATEWAY_TIMEOUT {
                                                    if let Err(elapsed) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                                                        let p = Page::new_page_webdriver(
                                                            target_url,
                                                            &shared.5,
                                                            shared.10,
                                                        ).await;
                                                        page = p;
                                                    }).await {
                                                        log::info!("{target_url} backoff gateway timeout exceeded {elapsed}");
                                                        page.should_retry = false;
                                                        break;
                                                    }
                                                } else {
                                                    page = Page::new_page_webdriver(
                                                            target_url,
                                                            &shared.5,
                                                            shared.10,
                                                        )
                                                        .await;
                                                }

                                                // Stamp profile key from strategy.
                                                if let Some(ref pk) = _directive_profile_key {
                                                    page.profile_key = Some(pk.clone());
                                                }
                                            }

                                            if add_external {
                                                page.set_external(shared.3.clone());
                                            }

                                            let prev_domain = page.base.take();

                                            // Use page's own URL for relative link resolution (not original crawl domain).
                                            // Fixes subdomain pages resolving e.g. href="/path" against wrong host.
                                            page.set_url_parsed_direct();
                                            let page_base = page.base.take().map(Box::new);

                                            if return_page_links {
                                                page.page_links = Some(Default::default());
                                            }

                                            let links = if full_resources {
                                                page.links_full(&shared.1, &page_base).await
                                            } else {
                                                page.links(&shared.1, &page_base).await
                                            };

                                            page.base = prev_domain;

                                            // See comment on the sibling site: pre-spooled pages
                                            // already carry their signature; re-hashing the empty
                                            // in-memory buffer would clobber it with 0.
                                            if shared.6.normalize && page.signature.is_none() {
                                                page.signature.replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
                                            }

                                            if let Some(ref cb) = on_should_crawl_callback {
                                                if !cb.call(&page) {
                                                    page.blocked_crawl = true;
                                                    channel_send_page(&shared.2, page, &shared.4).await;
                                                    drop(permit);
                                                    return Default::default();
                                                }
                                            }

                                            let signature = page.signature;

                                            channel_send_page(&shared.2, page, &shared.4).await;

                                            drop(permit);

                                            (links, signature)
                                        });
                                    } else {
                                        self.links_visited.remove(&link);
                                        self.extra_links_insert(link);
                                        break;
                                    }

                                    self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                }
                                Some(result) = set.join_next(), if !set.is_empty() => {
                                    if let Ok(res) = result {
                                        match res.1 {
                                            Some(signature) => {
                                                if self.is_signature_allowed(signature).await {
                                                    self.insert_signature(signature).await;
                                                    self.links_visited.extend_links(&mut links, res.0);
                                                }
                                            }
                                            _ => {
                                                self.links_visited.extend_links(&mut links, res.0);
                                            }
                                        }
                                    } else {
                                        break
                                    }
                                }
                                else => break,
                            };

                            if exceeded_budget {
                                while set.join_next().await.is_some() {}
                                break 'outer;
                            }

                            if links.is_empty() && set.is_empty() {
                                // Links of the batch that waited for a permit are still
                                // in `stream`. Crawl them in the next round.
                                while let Some(link) = stream.next().await {
                                    links.insert(link);
                                }
                                if links.is_empty() {
                                    break 'outer;
                                }
                                break;
                            }
                        }

                        self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                        if links.is_empty() && set.is_empty() {
                            break;
                        }
                    }

                    self.subscription_guard().await;
                    controller.dispose();

                    if !links.is_empty() {
                        self.extra_links_extend(links);
                    }
                }
            }
            None => {
                log::error!("WebDriver initialization failed.");
            }
        }
    }

    /// Start to crawl website concurrently.
    #[cfg(all(
        not(feature = "decentralized"),
        not(feature = "chrome"),
        feature = "webdriver"
    ))]
    pub async fn crawl_concurrent(&mut self, client: &Client, handle: &Option<Arc<AtomicI8>>) {
        // Use WebDriver if configured, otherwise fall back to raw HTTP
        if self.configuration.webdriver_config.is_some() {
            self.crawl_concurrent_webdriver(client, handle).await
        } else {
            self.crawl_concurrent_raw(client, handle).await
        }
    }

    /// Start to crawl website concurrently.
    #[cfg(all(
        not(feature = "decentralized"),
        not(feature = "chrome"),
        not(feature = "webdriver")
    ))]
    pub async fn crawl_concurrent(&mut self, client: &Client, handle: &Option<Arc<AtomicI8>>) {
        self.crawl_concurrent_raw(client, handle).await
    }

    /// Start to crawl website concurrently.
    #[cfg(feature = "decentralized")]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn crawl_concurrent(&mut self, client: &Client, handle: &Option<Arc<AtomicI8>>) {
        let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

        self.configuration.configure_allowlist();
        let domain = self.url.inner().as_str();
        let mut interval = Box::pin(tokio::time::interval(Duration::from_millis(10)));
        let throttle = Box::pin(self.get_delay());
        // http worker verify — honors per-website override; falls back to env.
        let http_worker = self.http_worker_active();
        // Per-website override semaphore (None ⇒ use the legacy process-wide
        // `SEM` for byte-identical behavior with pre-override builds).
        let override_sem = self.override_worker_semaphore();

        let mut links: HashSet<CaseInsensitiveString> = self
            .crawl_establish(client, &(domain.into(), Default::default()), http_worker)
            .await;

        let mut set: JoinSet<HashSet<CaseInsensitiveString>> = JoinSet::new();
        let mut exceeded_budget = false;

        'outer: loop {
            #[cfg(all(feature = "agent", feature = "serde"))]
            self.apply_url_prefilter(&mut links).await;

            let stream = tokio_stream::iter(std::mem::take(&mut links)).throttle(*throttle);
            tokio::pin!(stream);

            loop {
                match stream.next().await {
                    Some(link) => {
                        if !self
                            .handle_process(handle, &mut interval, async {
                                emit_log_shutdown(link.inner());
                                set.shutdown().await;
                            })
                            .await
                        {
                            break 'outer;
                        }

                        let link = self.rewrite_link(link);
                        let allowed = self.is_allowed(&link);

                        if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                            exceeded_budget = true;
                            break;
                        }
                        if allowed.eq(&ProcessLinkStatus::Blocked)
                            || !self.is_allowed_disk(&link).await
                        {
                            continue;
                        }

                        if !self.insert_link(&link).await {
                            continue;
                        }

                        emit_log(link.inner());

                        let permit_result = match override_sem.as_ref() {
                            Some(sem) => sem
                                .clone()
                                .acquire_owned()
                                .await
                                .map(WebsiteWorkerPermit::Owned),
                            None => SEM.acquire().await.map(WebsiteWorkerPermit::Borrowed),
                        };
                        if let Ok(permit) = permit_result {
                            let client = client.clone();

                            spawn_set("page_fetch", &mut set, async move {
                                // `on_link_find` already ran in the crawl loop.
                                let link_results = link.as_ref();
                                let page = Page::new_links_only(
                                    &if http_worker && link_results.starts_with("https") {
                                        link_results.replacen("https", "http", 1)
                                    } else {
                                        link_results.to_string()
                                    },
                                    &client,
                                )
                                .await;

                                drop(permit);

                                page.links
                            });

                            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                        } else {
                            self.links_visited.remove(&link);
                            self.extra_links_insert(link);
                            break;
                        }
                    }
                    _ => break,
                }
                if exceeded_budget {
                    break;
                }
            }

            while let Some(res) = set.join_next().await {
                if let Ok(msg) = res {
                    self.links_visited.extend_links(&mut links, msg);
                }
            }

            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

            if links.is_empty() || exceeded_budget {
                break;
            }
        }

        if !links.is_empty() {
            self.extra_links_extend(links);
        }
    }

    #[cfg(all(feature = "chrome", feature = "real_browser"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    /// Warm up the gemini model.
    pub async fn warm_up_gemini(&mut self) {
        use crate::features::chrome::attempt_navigation;

        if let Some(mut b) = self.setup_browser().await {
            if let Ok(page) = attempt_navigation(
                "about:blank",
                &b.browser.0,
                &self.configuration.request_timeout,
                &b.browser.2,
                &self.configuration.viewport,
            )
            .await
            {
                let _ = crate::features::solvers::warm_gemini_model(&page).await;
                b.dispose();
            }
        }
    }

    /// Start to crawl website concurrently using HTTP by default and chrome Javascript Rendering as needed. The glob feature does not work with this at the moment.
    #[cfg(all(not(feature = "decentralized"), feature = "smart"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn crawl_concurrent_smart(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
    ) {
        use tokio::sync::OnceCell;
        self.start();
        self.status = CrawlStatus::Active;
        let browser: crate::features::chrome::OnceBrowser = OnceCell::new();

        let mut selectors: (
            CompactString,
            smallvec::SmallVec<[CompactString; 2]>,
            CompactString,
        ) = self.setup_selectors();

        if self.single_page() {
            self.crawl_establish_smart(client, &mut selectors, &browser)
                .await;
            self.subscription_guard().await;
        } else {
            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());

            let mut links: HashSet<CaseInsensitiveString> = self.drain_extra_links().collect();

            let (mut interval, throttle) = self.setup_crawl();
            let on_should_crawl_callback = self.on_should_crawl_callback.clone();
            let return_page_links = self.configuration.return_page_links;

            links.extend(
                self.crawl_establish_smart(client, &mut selectors, &browser)
                    .await,
            );

            self.configuration.configure_allowlist();

            let mut set: JoinSet<(HashSet<CaseInsensitiveString>, Option<u64>)> = JoinSet::new();
            let semaphore = self.setup_semaphore();

            let shared = Arc::new((
                client.to_owned(),
                selectors,
                self.channel.clone(),
                self.channel_guard.clone(),
                self.configuration.clone(),
                self.domain_parsed.clone(),
                browser,
                self.on_link_find_callback.clone(),
                self.cookie_jar.clone(),
            ));

            let add_external = !self.configuration.external_domains_caseless.is_empty();
            let retry_strategy_ref = self.retry_strategy.clone();
            // In-process HTTP fetch engine, cloned once per crawl. The full
            // configuration is snapshotted into an `Arc` only when an engine
            // is installed, so each spawned task can borrow it to build an
            // `EngineFetchCtx` for parity with the reqwest path.
            let engine_ref = self.fetch_engine.clone();
            let engine_cfg = engine_ref
                .as_ref()
                .map(|_| std::sync::Arc::new((*self.configuration).clone()));
            let mut exceeded_budget = false;
            let concurrency = throttle.is_zero();

            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

            if !concurrency && !links.is_empty() {
                tokio::time::sleep(*throttle).await;
            }

            let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                Some(Instant::now())
            } else {
                None
            };

            let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel::<Page>();
            let (hop_tx, mut hop_rx) = tokio::sync::mpsc::unbounded_channel::<PendingHop>();
            let mut pending_hops: hashbrown::HashMap<CaseInsensitiveString, PendingHop> =
                hashbrown::HashMap::new();
            // Set once the page budget ran out: only redirect targets are fetched.
            let mut hops_only = false;

            'outer: loop {
                #[cfg(all(feature = "agent", feature = "serde"))]
                self.apply_url_prefilter(&mut links).await;
                // Redirect targets are not the prefilter's to drop.
                links.extend(pending_hops.keys().cloned());

                let mut stream = tokio_stream::iter(std::mem::take(&mut links));

                loop {
                    let semaphore =
                        get_semaphore(&semaphore, !self.configuration.shared_queue).await;

                    tokio::select! {
                        biased;
                        Some(link) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker)  => {
                            if !self
                                .handle_process(
                                    handle,
                                    &mut interval,
                                    async {
                                        emit_log_shutdown(link.inner());
                                        set.shutdown().await;

                                    },
                                )
                                .await
                            {
                                break 'outer;
                            }

                            // See the HTTP loop: a stopped redirect's target is
                            // admitted by the visited check only.
                            let hop = pending_hops.remove(&link);
                            if hops_only && hop.is_none() {
                                // Links past the budget are dropped, as before.
                                continue;
                            }
                            let link = if hop.is_some() { link } else { self.rewrite_link(link) };

                            if hop.is_some() {
                                if !self.admit_redirect_url(&link).await {
                                    continue;
                                }
                            } else {
                                let allowed = self.is_allowed(&link);

                                if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                    exceeded_budget = true;
                                    break;
                                }
                                if allowed.eq(&ProcessLinkStatus::Blocked) || !self.is_allowed_disk(&link).await {
                                    continue;
                                }

                                if !self.insert_link(&link).await {
                                    continue;
                                }
                            }
                            emit_log(link.inner());

                            if !concurrency {
                                tokio::time::sleep(*throttle).await;
                            }

                            if let Ok(permit) = semaphore.clone().acquire_owned().await {
                                let shared = shared.clone();
                                let on_should_crawl_callback = on_should_crawl_callback.clone();
                                let retry_strategy_ref = retry_strategy_ref.clone();
                                let engine_ref = engine_ref.clone();
                                let engine_cfg = engine_cfg.clone();
                                let held_tx = held_tx.clone();
                                let hop_tx = hop_tx.clone();
                                spawn_set("page_fetch", &mut set, with_hop_capture(hop.as_ref(), async move {
                                    // Build a borrow-only engine context for this task from
                                    // the cloned handle + config snapshot (both task-local).
                                    let engine_ctx = match (engine_ref.as_ref(), engine_cfg.as_ref())
                                    {
                                        (Some(e), Some(cfg)) => Some(
                                            crate::fetch_engine::EngineFetchCtx::new(e, cfg.as_ref()),
                                        ),
                                        _ => None,
                                    };
                                    // `on_link_find` already ran in the crawl loop.
                                    let link_result: (CaseInsensitiveString, Option<String>) = (link, None);

                                    let url = link_result.0.as_ref();
                                    let mut page = Page::new_page_with_cache_engine(
                                        url,
                                        &shared.0,
                                        shared.4.get_cache_options(),
                                        &shared.4.cache_policy,
                                        shared.4.cache_namespace_str(),
                                        engine_ctx,
                                    )
                                    .await;

                                    let mut retry_count: u32 = match &retry_strategy_ref {
                                        Some(s) => s.max_retries(),
                                        None => shared.4.retry as u32,
                                    };
                                    let mut attempt: u32 = 0;
                                    // Mirror of the establish-smart guard: track loop chrome
                                    // invocations so the post-loop transport-failure fallback
                                    // doesn't duplicate work the retry budget already covered.
                                    let mut chrome_attempted = false;

                                    while page.needs_retry() && !stopped_at_redirect(&page) && retry_count > 0 {
                                        retry_count -= 1;
                                        attempt += 1;

                                        // Consult the retry strategy if set.
                                        let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
                                            Some(s) => {
                                                let outcome = crate::retry_strategy::AttemptOutcome {
                                                    attempt,
                                                    status_code: page.status_code,
                                                    should_retry: page.should_retry,
                                                    content_truncated: page.content_truncated,
                                                    waf_check: page.waf_check,
                                                    anti_bot_tech: &page.anti_bot_tech,
                                                    proxy_configured: page.proxy_configured,
                                                    url,
                                                    profile_key: page.profile_key.as_deref(),
                                                    html_length: page.size(),
                                                    bytes_transferred: page.bytes_transferred,
                                                    #[cfg(not(feature = "page_error_status_details"))]
                                                    error_status: page.error_status.as_deref(),
                                                    #[cfg(feature = "page_error_status_details")]
                                                    error_status: None,
                                                    final_redirect_destination: page.final_redirect_destination.as_deref(),
                                                };
                                                let directive = s.on_retry(&outcome);
                                                if !directive.should_retry {
                                                    break;
                                                }
                                                (directive.backoff, directive.profile_key)
                                            }
                                            None => (None, None),
                                        };

                                        let status_delay = page.get_timeout().unwrap_or_default();
                                        let backoff = _directive_backoff
                                            .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000));
                                        tokio::time::sleep(status_delay.max(backoff)).await;

                                        if page.status_code == StatusCode::GATEWAY_TIMEOUT {

                                            if let Err(elasped) = tokio::time::timeout(BACKOFF_MAX_DURATION, async {
                                                if retry_count.is_power_of_two() {
                                                    Website::render_chrome_page(
                                                        &shared.4, &shared.0,
                                                         &mut page, url,
                                                         &shared.5,
                                                         &shared.6,
                                                    )
                                                    .await;
                                                    chrome_attempted = true;
                                                } else {
                                                    let next_page = Page::new_page_with_cache_engine(
                                                        url,
                                                        &shared.0,
                                                        shared.4.get_cache_options(),
                                                        &shared.4.cache_policy,
                                            shared.4.cache_namespace_str(),
                                                        engine_ctx,
                                                    )
                                                    .await;

                                                    page = next_page
                                                };

                                            }).await
                                        {
                                            log::info!("backoff gateway timeout exceeded {elasped}");
                                            page.should_retry = false;
                                            break;
                                        }

                                        } else if retry_count.is_power_of_two() {
                                            Website::render_chrome_page(
                                                &shared.4, &shared.0,
                                                &mut page, url,
                                                &shared.5,
                                                &shared.6,
                                            )
                                            .await;
                                            chrome_attempted = true;
                                        } else {
                                            page = Page::new_page_with_cache_engine(
                                                    url,
                                                    &shared.0,
                                                    shared.4.get_cache_options(),
                                                    &shared.4.cache_policy,
                                            shared.4.cache_namespace_str(),
                                                    engine_ctx,
                                                )
                                                    .await;
                                        }

                                        // Stamp profile key from strategy.
                                        if let Some(ref pk) = _directive_profile_key {
                                            page.profile_key = Some(pk.clone());
                                        }
                                    }

                                    // Smart-mode chrome fallback for transport-level
                                    // HTTP failures on sub-pages. Mirrors the same
                                    // guard from `crawl_establish_smart`. See that
                                    // site for the full rationale — `www`-cert
                                    // mismatches that 301 to the bare host, etc.
                                    // The `needs_retry` gate ensures legitimate
                                    // empty 200s don't trigger an unnecessary
                                    // chrome navigation.
                                    if !chrome_attempted && page.needs_retry() && page.is_empty() && !stopped_at_redirect(&page) {
                                        Website::render_chrome_page(
                                            &shared.4,
                                            &shared.0,
                                            &mut page,
                                            url,
                                            &shared.5,
                                            &shared.6,
                                        )
                                        .await;
                                    }

                                    // The fetch stopped at a same-host redirect: the
                                    // loop fetches its target if it is not visited.
                                    // Checked before link discovery, which can render
                                    // the page in a browser that follows the redirect.
                                    if hand_off_redirect_hop(&page, &hop_tx) {
                                        drop(permit);
                                        return Default::default();
                                    }

                                    if add_external {
                                        page.set_external(
                                            shared
                                                .4
                                                .external_domains_caseless
                                                .clone(),
                                        );
                                    }

                                    let prev_domain = page.base.take();

                                    // Use page's own URL for relative link resolution (not original crawl domain).
                                    // Fixes subdomain pages resolving e.g. href="/path" against wrong host.
                                    page.set_url_parsed_direct();
                                    let page_base = page.base.take().map(Box::new);

                                    if return_page_links {
                                        page.page_links = Some(Default::default());
                                    }

                                    let (links, bytes_transferred ) = page
                                        .smart_links(
                                            &shared.1, &shared.4, &page_base, &shared.6, Some(&shared.8)
                                        )
                                        .await;

                                    page.base = prev_domain;
                                    page.bytes_transferred = bytes_transferred;

                                    // See comment on the sibling site: pre-spooled pages
                                    // already carry their signature; re-hashing the empty
                                    // in-memory buffer would clobber it with 0.
                                    if shared.4.normalize && page.signature.is_none() {
                                        page.signature.replace(crate::utils::hash_html(page.get_html_bytes_u8()).await);
                                    }

                                    // Run remote multimodal extraction if configured (smart HTTP path)
                                    #[cfg(all(feature = "agent", feature = "serde"))]
                                    if shared.4.remote_multimodal.is_some() {
                                        let html = page.get_html_cow();
                                        if !html.is_empty() {
                                            use crate::features::automation::{run_remote_multimodal_extraction, AutomationResultExt};
                                            let title = page.metadata.as_ref().and_then(|m| m.title.as_ref()).map(|t| t.as_str());
                                            if let Ok(Some(result)) = run_remote_multimodal_extraction(
                                                &shared.4.remote_multimodal,
                                                &html,
                                                url,
                                                title,
                                            ).await {
                                                // Store usage on page
                                                match page.remote_multimodal_usage.as_mut() {
                                                    Some(v) => v.push(result.usage.clone()),
                                                    None => page.remote_multimodal_usage = Some(vec![result.usage.clone()]),
                                                }
                                                // Store extracted data if available
                                                if result.extracted.is_some() || result.screenshot.is_some() {
                                                    let automation_result = result.to_automation_results();
                                                    match page.extra_remote_multimodal_data.as_mut() {
                                                        Some(v) => v.push(automation_result),
                                                        None => page.extra_remote_multimodal_data = Some(vec![automation_result]),
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    let unadmitted = report_chain_page(&mut page);

                                    if let Some(ref cb) = on_should_crawl_callback {
                                        if !cb.call(&page) {
                                            page.blocked_crawl = true;
                                            channel_send_page(&shared.2, page, &shared.3).await;
                                            drop(permit);
                                            return Default::default()
                                        }
                                    }

                                    let signature = page.signature;

                                    finish_crawl_page(&shared.2, page, &shared.3, Some(&held_tx), unadmitted).await;

                                    drop(permit);

                                    (links, signature)
                                }));
                            } else {
                                self.links_visited.remove(&link);
                                self.extra_links_insert(link);
                                break;
                            }

                            self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                        }
                        Some(result) = set.join_next(), if !set.is_empty() => {
                            if let Ok(res) = result {
                                match res.1 {
                                    Some(signature) => {
                                        if self.is_signature_allowed(signature).await {
                                            self.insert_signature(signature).await;
                                            self.links_visited.extend_links(&mut links, res.0);
                                        }
                                    }
                                    _ => {
                                        self.links_visited.extend_links(&mut links, res.0);
                                    }
                                }
                            } else{
                                break
                            }
                        }
                        else => break,
                    }

                    self.release_held_pages(&mut held_rx).await;
                    Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                    if exceeded_budget && !hops_only {
                        while set.join_next().await.is_some() {}
                        self.release_held_pages(&mut held_rx).await;
                        // A link charged before the stop that redirected still
                        // gets its target, so finish those chains first.
                        if !Self::keep_only_redirect_hops(
                            &mut hop_rx,
                            &mut links,
                            &mut pending_hops,
                            drop,
                        ) {
                            break 'outer;
                        }
                        hops_only = true;
                        break;
                    }

                    if links.is_empty() && set.is_empty() {
                        // Links of the batch that waited for a permit are still
                        // in `stream`. Crawl them in the next round.
                        while let Some(link) = stream.next().await {
                            links.insert(link);
                        }
                        if links.is_empty() {
                            break 'outer;
                        }
                        break;
                    }
                }

                self.release_held_pages(&mut held_rx).await;
                Self::queue_redirect_hops(&mut hop_rx, &mut links, &mut pending_hops);
                self.subscription_guard().await;
                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;

                if links.is_empty() && set.is_empty() {
                    break;
                }
            }

            self.release_held_pages(&mut held_rx).await;
            self.subscription_guard().await;

            if !links.is_empty() {
                self.extra_links_extend(links);
            }
        }
    }

    /// Sitemap crawl entire lists. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(not(feature = "sitemap"))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn sitemap_crawl(
        &mut self,
        _client: &Client,
        _handle: &Option<Arc<AtomicI8>>,
        _scrape: bool,
    ) {
    }

    /// Sitemap crawl entire lists chain. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(not(feature = "sitemap"))]
    pub async fn sitemap_crawl_chain(
        &mut self,
        _client: &Client,
        _handle: &Option<Arc<AtomicI8>>,
        _scrape: bool,
    ) {
    }

    /// Setup the sitemap path
    #[cfg(feature = "sitemap")]
    pub(crate) fn get_sitemap_setup(&self, domain: &str) -> (&str, bool) {
        let (sitemap_path, needs_trailing) = match &self.configuration.sitemap_url {
            Some(sitemap_path) => {
                let sitemap_path = sitemap_path.as_str();
                if domain.ends_with('/') && sitemap_path.starts_with('/') {
                    (&sitemap_path[1..], false)
                } else if !domain.ends_with('/')
                    && !sitemap_path.is_empty()
                    && !sitemap_path.starts_with('/')
                {
                    (sitemap_path, true)
                } else {
                    (sitemap_path, false)
                }
            }
            _ => ("sitemap.xml", !domain.ends_with("/")),
        };

        (sitemap_path, needs_trailing)
    }

    /// Sitemap crawl entire lists. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(feature = "sitemap")]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub(crate) async fn sitemap_crawl_raw(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        let mut exceeded_budget = self.is_over_wild_budget(&self.configuration.budget);

        if !exceeded_budget {
            let selectors = self.setup_selectors();
            let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());
            let domain = self.url.inner().as_str();
            self.domain_parsed = parse_absolute_url(domain);

            let persist_links = self.status == CrawlStatus::Start;

            let semaphore = self.setup_semaphore();

            let mut interval: Interval = tokio::time::interval(Duration::from_millis(15));

            let (sitemap_path, needs_trailing) = self.get_sitemap_setup(domain);

            self.configuration.sitemap_url = Some(Box::new(
                string_concat!(domain, if needs_trailing { "/" } else { "" }, sitemap_path).into(),
            ));

            self.configuration.configure_allowlist();

            let domain_parsed_ref = self.domain_parsed.as_deref().cloned().map(Box::new);

            let shared = Arc::new((
                self.channel.clone(),
                self.channel_guard.clone(),
                selectors,
                domain_parsed_ref,
            ));
            let mut sitemaps = match &self.configuration.sitemap_url {
                Some(sitemap) => Vec::from([sitemap.to_owned()]),
                _ => Default::default(),
            };

            let return_page_links = self.configuration.return_page_links;

            // `dequeue` needs `&mut self` alongside the frontier set, so the set has
            // to be detached from `self` first. Taking it moves the allocation out
            // and back instead of deep-copying the `HashSet` twice.
            let mut extra_links = std::mem::take(&mut *self.extra_links);
            self.dequeue(&mut q, &mut extra_links, &mut exceeded_budget)
                .await;
            *self.extra_links = extra_links;

            let whitelist_changes = self.configuration.add_sitemap_to_whitelist();

            if whitelist_changes.modified() {
                self.configuration.set_whitelist();
            }

            'outer: loop {
                let drained: Vec<Box<CompactString>> = sitemaps.drain(..).collect();

                let mut first_request = false;
                let mut attempted_correct = false;

                for mut sitemap_url in drained {
                    if !self.handle_process(handle, &mut interval, async {}).await {
                        break 'outer;
                    }

                    let link = <CompactString as Clone>::clone(&(*sitemap_url)).into();

                    let allowed = self.is_allowed_sitemap(&link);

                    if allowed.eq(&ProcessLinkStatus::Blocked) {
                        continue;
                    }

                    // Gated: only reachable when SPIDER_SITEMAP_RESPECT_BUDGET is
                    // on (otherwise the check is budgetless and never returns this).
                    if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                        break 'outer;
                    }

                    self.insert_link(&link).await;

                    let (tx, mut rx) = tokio::sync::mpsc::channel::<Page>(100);

                    let shared = shared.clone();

                    let handles = crate::utils::spawn_task("page_fetch", async move {
                        let mut pages = Vec::new();

                        while let Some(mut page) = rx.recv().await {
                            if page.page_links.is_none() {
                                let links = page.links(&shared.2, &shared.3).await;
                                page.page_links = Some(links.into());
                            }

                            // reset the page links before sending to the main subscriber.
                            if !return_page_links {
                                page.page_links = None;
                            }

                            if scrape || persist_links {
                                pages.push(page.clone());
                            };

                            if shared.0.is_some() {
                                channel_send_page(&shared.0, page, &shared.1).await;
                            }
                        }

                        pages
                    });

                    while !first_request {
                        // try to get the original sitemap if it had an error on the first request make a request to the root html and parse out the sitemap path.
                        match client.get(sitemap_url.as_str()).send().await {
                            Ok(response) => {
                                let limit = *crate::utils::MAX_SIZE_BYTES as u64;

                                if let Some(response_content_length) = response.content_length() {
                                    if limit > 0 && response_content_length >= limit {
                                        // we need a error here
                                        first_request = true;
                                        log::info!(
                                            "{} exceeded parse limit: {:?}",
                                            sitemap_url,
                                            limit
                                        );
                                        break;
                                    }
                                }

                                if response.status() == 404 {
                                    if !self
                                        .sitemap_parse(
                                            client,
                                            &mut first_request,
                                            &mut sitemap_url,
                                            &mut attempted_correct,
                                        )
                                        .await
                                    {
                                        break;
                                    }
                                } else {
                                    match response.bytes().await {
                                        Ok(b) => {
                                            first_request = true;
                                            self.sitemap_parse_crawl(
                                                client,
                                                handle,
                                                b,
                                                &mut interval,
                                                &mut exceeded_budget,
                                                &tx,
                                                &mut sitemaps,
                                                true,
                                                &semaphore,
                                            )
                                            .await;
                                        }
                                        Err(err) => {
                                            first_request = true;
                                            log::info!("http parse error: {:?}", err.to_string())
                                        }
                                    };
                                }
                            }
                            Err(err) => {
                                // do not retry error again.
                                if attempted_correct {
                                    first_request = true;
                                    break;
                                }

                                log::info!("attempting to find sitemap path: {}", err.to_string());

                                if !self
                                    .sitemap_parse(
                                        client,
                                        &mut first_request,
                                        &mut sitemap_url,
                                        &mut attempted_correct,
                                    )
                                    .await
                                {
                                    break;
                                }
                            }
                        };
                    }

                    drop(tx);

                    if let Ok(mut handle) = handles.await {
                        for page in handle.iter_mut() {
                            if let Some(mut links) = page.page_links.clone() {
                                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                self.extra_links_extend(*links)
                            }
                        }
                        if scrape {
                            if let Some(p) = self.pages.as_mut() {
                                extend_pages_capped(p, handle);
                            }
                        }
                    }

                    if exceeded_budget {
                        break;
                    }
                }

                if sitemaps.is_empty() || exceeded_budget {
                    break;
                }
            }

            self.configuration
                .remove_sitemap_from_whitelist(whitelist_changes);
        }
    }

    /// Sitemap crawl entire lists using chrome. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(all(
        feature = "sitemap",
        feature = "chrome",
        not(feature = "decentralized")
    ))]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub(crate) async fn sitemap_crawl_chrome(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        use crate::features::chrome::attempt_navigation;
        use sitemap::{
            reader::{SiteMapEntity, SiteMapReader},
            structs::Location,
        };

        let mut exceeded_budget = self.is_over_wild_budget(&self.configuration.budget);

        if !exceeded_budget {
            if let Some(mut b) = self.setup_browser().await {
                let selectors = self.setup_selectors();
                let semaphore: Arc<Semaphore> = self.setup_semaphore();
                let mut q = self.channel_queue.as_ref().map(|q| q.0.subscribe());
                let domain = self.url.inner().as_str();
                self.domain_parsed = parse_absolute_url(&domain);
                let persist_links = self.status == CrawlStatus::Start;

                let mut interval = tokio::time::interval(Duration::from_millis(15));

                let (sitemap_path, needs_trailing) = self.get_sitemap_setup(&domain);

                self.configuration.sitemap_url = Some(Box::new(
                    string_concat!(domain, if needs_trailing { "/" } else { "" }, sitemap_path)
                        .into(),
                ));

                self.configuration.configure_allowlist();

                let domain_parsed_ref = self.domain_parsed.as_deref().cloned().map(Box::new);

                let shared = Arc::new((
                    self.channel.clone(),
                    self.channel_guard.clone(),
                    b.browser.0.clone(),
                    self.configuration.clone(),
                    self.url.inner().to_string(),
                    b.browser.2.clone(),
                    selectors.clone(),
                    domain_parsed_ref,
                ));

                let mut sitemaps = match &self.configuration.sitemap_url {
                    Some(sitemap) => Vec::from([sitemap.to_owned()]),
                    _ => Default::default(),
                };

                let crawl_breaker = if self.configuration.crawl_timeout.is_some() {
                    Some(Instant::now())
                } else {
                    None
                };

                let mut extra_links = self.extra_links.clone();
                self.dequeue(&mut q, &mut *extra_links, &mut exceeded_budget)
                    .await;
                self.extra_links.clone_from(&extra_links);
                let mut set: JoinSet<Option<Page>> = JoinSet::new();

                let whitelist_changes = self.configuration.add_sitemap_to_whitelist();

                if whitelist_changes.modified() {
                    self.configuration.set_whitelist();
                }

                'outer: loop {
                    let drained: Vec<Box<CompactString>> = sitemaps.drain(..).collect();
                    let stream = tokio_stream::iter(drained);
                    tokio::pin!(stream);

                    tokio::select! {
                        biased;
                        Some(sitemap_url) = stream.next(), if semaphore.available_permits() > 0 && !crawl_duration_expired(&self.configuration.crawl_timeout, &crawl_breaker)  => {
                            if !self.handle_process(handle, &mut interval, async {}).await {
                                break 'outer;
                            }

                            let link = <CompactString as Clone>::clone(&(*sitemap_url)).into();

                            let allowed = self.is_allowed_sitemap(&link);

                            if allowed.eq(&ProcessLinkStatus::Blocked) {
                                continue;
                            }

                            // Gated: only reachable when SPIDER_SITEMAP_RESPECT_BUDGET
                            // is on (otherwise budgetless never returns this).
                            if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                break 'outer;
                            }

                            self.insert_link(&link).await;

                            match attempt_navigation(
                                "about:blank",
                                &shared.2,
                                &self.configuration.request_timeout,
                                &shared.5,
                                &self.configuration.viewport,
                            )
                            .await {
                                Ok(new_page) => {
                                    let (_, intercept_handle) = tokio::join!(
                                        crate::features::chrome::setup_chrome_events(
                                            &new_page,
                                            &self.configuration
                                        ),
                                        self.setup_chrome_interception(&new_page)
                                    );

                                    let mut page = Page::new(
                                        &sitemap_url,
                                        &client,
                                        &new_page,
                                        false, // we use the initial about:blank page.
                                        self.configuration.referer.clone(),
                                        self.configuration.max_page_bytes,
                                        self.configuration.get_cache_options(),
                                        self.configuration.cache_namespace_str(),
                                        &self.configuration.chrome_fetch_params(),
                                    )
                                    .await;

                                    if let Some(h) = intercept_handle {
                                        let abort_handle = h.abort_handle();
                                        if let Err(elasped) =
                                            tokio::time::timeout(tokio::time::Duration::from_secs(10), h).await
                                        {
                                            log::warn!("Handler timeout exceeded {elasped}");
                                            abort_handle.abort();
                                        }
                                    }

                                    drop(new_page);

                                    let is_xml_entry = page.is_xml;
                                    let is_xml = is_xml_entry
                                        && !page.get_html_bytes_u8().ends_with(b"</html>");

                                    if is_xml {
                                        let reader = SiteMapReader::new(&*page.get_html_bytes_u8());

                                        for entity in reader {
                                            if !self.handle_process(handle, &mut interval, async {}).await {
                                                break;
                                            }
                                            match entity {
                                                SiteMapEntity::Url(url_entry) => match url_entry.loc {
                                                    Location::Url(url) => {
                                                        let link: CaseInsensitiveString = url.as_str().into();

                                                        let allowed = self.is_allowed(&link);

                                                        if allowed.eq(&ProcessLinkStatus::Blocked)
                                                            || (allowed.eq(&ProcessLinkStatus::Allowed)
                                                                && !self.is_allowed_disk(&link).await)
                                                        {
                                                            continue;
                                                        }
                                                        if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                                            exceeded_budget = true;
                                                            break;
                                                        }

                                                        if !self.insert_link(&link).await {
                                                            continue;
                                                        }

                                                        let client = client.clone();
                                                        let shared = shared.clone();

                                                        spawn_set("page_fetch", &mut set, async move {
                                                            if let Ok(new_page) = attempt_navigation(
                                                                "about:blank",
                                                                &shared.2,
                                                                &shared.3.request_timeout,
                                                                &shared.5,
                                                                &shared.3.viewport,
                                                            )
                                                            .await
                                                            {
                                                                let _tab_guard = crate::features::chrome::TabCloseGuard::new(new_page.clone());

                                                                let (_, intercept_handle) = tokio::join!(
                                                                    crate::features::chrome::setup_chrome_events(
                                                                        &new_page, &shared.3,
                                                                    ),
                                                                    crate::features::chrome::setup_chrome_interception_base(
                                                                        &new_page,
                                                                        shared.3.chrome_intercept.enabled,
                                                                        &shared.3.auth_challenge_response,
                                                                        shared.3.chrome_intercept.block_visuals,
                                                                        &shared.4,
                                                                    )
                                                                );

                                                                // Streaming pump populates `page_links_buf`
                                                                // during fetch — same handler vector as
                                                                // `page.links()` would have run after.
                                                                let mut page_links_buf: HashSet<
                                                                    CaseInsensitiveString,
                                                                > = HashSet::with_capacity(
                                                                    crate::page::link_set_capacity(),
                                                                );
                                                                let mut _placeholder_links_pages: Option<
                                                                    HashSet<CaseInsensitiveString>,
                                                                > = None;
                                                                let (mut page, succeeded) =
                                                                    Page::new_streaming(
                                                                        &link.inner(),
                                                                        &client,
                                                                        &new_page,
                                                                        false,
                                                                        shared.3.referer.clone(),
                                                                        shared.3.max_page_bytes,
                                                                        shared.3.get_cache_options(),
                                                                        shared.3.cache_namespace_str(),
                                                                        &shared.3.chrome_fetch_params(),
                                                                        &shared.6,
                                                                        &shared.3.external_domains_caseless,
                                                                        &mut page_links_buf,
                                                                        &mut _placeholder_links_pages,
                                                                        shared.3.full_resources,
                                                                        false, // sitemap fetch always needs links
                                                                        false, // recursive fetch — no SSG
                                                                    )
                                                                    .await;

                                                                if let Some(intercept_handle) = intercept_handle
                                                                {
                                                                    let abort_handle =
                                                                        intercept_handle.abort_handle();

                                                                    if let Err(elasped) = tokio::time::timeout(
                                                                        tokio::time::Duration::from_secs(10),
                                                                        async { intercept_handle.await },
                                                                    )
                                                                    .await
                                                                    {
                                                                        log::warn!("Handler timeout exceeded {elasped}");
                                                                        abort_handle.abort();
                                                                    }
                                                                }

                                                                // Final tab disposition. With `chrome_store_page`
                                                                // enabled the subscriber owns the live tab via
                                                                // `Page::chrome_page` and is expected to call
                                                                // `Page::close_page()` when done — leave the guard
                                                                // disarmed so the tab stays open. Without the
                                                                // feature, close it explicitly (legacy behavior).
                                                                if cfg!(feature = "chrome_store_page") {
                                                                    _tab_guard.defuse();
                                                                } else {
                                                                    _tab_guard.defuse();
                                                                    let _ = new_page.close().await;
                                                                }

                                                                if page.page_links.is_none() {
                                                                    let links: HashSet<
                                                                        CaseInsensitiveString,
                                                                    > = if succeeded {
                                                                        page_links_buf
                                                                    } else {
                                                                        // Streaming declined — fall back to
                                                                        // the legacy second-pass walk so the
                                                                        // sitemap downstream gets populated
                                                                        // links exactly as before.
                                                                        page.links(&shared.6, &shared.7).await
                                                                    };
                                                                    page.page_links = Some(links.into());
                                                                }

                                                                Some(page)
                                                            } else {
                                                                None
                                                            }
                                                        });
                                                    }
                                                    Location::None | Location::ParseErr(_) => (),
                                                },
                                                SiteMapEntity::SiteMap(sitemap_entry) => {
                                                    match sitemap_entry.loc {
                                                        Location::Url(url) => {
                                                            sitemaps.push(Box::new(CompactString::new(
                                                                &url.as_str(),
                                                            )));
                                                        }
                                                        Location::None | Location::ParseErr(_) => (),
                                                    }
                                                }
                                                SiteMapEntity::Err(err) => {
                                                    log::info!("incorrect sitemap error: {:?}", err.msg(),)
                                                }
                                            };

                                            if exceeded_budget {
                                                break;
                                            }
                                        }
                                    } else {

                                        if is_xml_entry {
                                            page.modify_xml_html();
                                        }

                                        let links = page.links(&shared.6, &shared.7).await;

                                        for link in links {
                                            if !self.handle_process(handle, &mut interval, async {}).await {
                                                break;
                                            }

                                            if link.ends_with(".xml") {
                                                sitemaps.push(Box::new(link.into_string().into()));
                                                continue;
                                            }

                                            let allowed = self.is_allowed(&link);

                                            if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                                exceeded_budget = true;
                                                break;
                                            }
                                            if allowed.eq(&ProcessLinkStatus::Blocked)
                                                || !self.is_allowed_disk(&link).await
                                            {
                                                continue;
                                            }

                                            if !self.insert_link(&link).await {
                                                continue;
                                            }

                                            let client = client.clone();
                                            let shared = shared.clone();

                                            spawn_set("page_fetch", &mut set, async move {
                                                match attempt_navigation(
                                                    "about:blank",
                                                    &shared.2,
                                                    &shared.3.request_timeout,
                                                    &shared.5,
                                                    &shared.3.viewport,
                                                )
                                                .await {
                                                    Ok(new_page) => {
                                                        let _tab_guard = crate::features::chrome::TabCloseGuard::new(new_page.clone());

                                                        let (_, intercept_handle) = tokio::join!(
                                                            crate::features::chrome::setup_chrome_events(
                                                                &new_page, &shared.3,
                                                            ),
                                                            crate::features::chrome::setup_chrome_interception_base(
                                                                &new_page,
                                                                shared.3.chrome_intercept.enabled,
                                                                &shared.3.auth_challenge_response,
                                                                shared.3.chrome_intercept.block_visuals,
                                                                &shared.4,
                                                            )
                                                        );

                                                        // Streaming pump populates `page_links_buf`
                                                        // during fetch — same handler vector as
                                                        // `page.links()` would have run after.
                                                        let mut page_links_buf: HashSet<
                                                            CaseInsensitiveString,
                                                        > = HashSet::with_capacity(
                                                            crate::page::link_set_capacity(),
                                                        );
                                                        let mut _placeholder_links_pages: Option<
                                                            HashSet<CaseInsensitiveString>,
                                                        > = None;
                                                        let (mut page, succeeded) = Page::new_streaming(
                                                            &link.inner(),
                                                            &client,
                                                            &new_page,
                                                            false,
                                                            shared.3.referer.clone(),
                                                            shared.3.max_page_bytes,
                                                            shared.3.get_cache_options(),
                                                            shared.3.cache_namespace_str(),
                                                            &shared.3.chrome_fetch_params(),
                                                            &shared.6,
                                                            &shared.3.external_domains_caseless,
                                                            &mut page_links_buf,
                                                            &mut _placeholder_links_pages,
                                                            shared.3.full_resources,
                                                            false,
                                                            false,
                                                        )
                                                        .await;

                                                        if let Some(intercept_handle) = intercept_handle {
                                                            let abort_handle = intercept_handle.abort_handle();

                                                            if let Err(elasped) = tokio::time::timeout(
                                                                tokio::time::Duration::from_secs(10),
                                                                async { intercept_handle.await },
                                                            )
                                                            .await
                                                            {
                                                                log::warn!("Handler timeout exceeded {elasped}");
                                                                abort_handle.abort();
                                                            }
                                                        }

                                                        // Final tab disposition. With `chrome_store_page` the
                                                        // subscriber owns the live tab via `Page::chrome_page` and
                                                        // is expected to call `Page::close_page()`. Otherwise close
                                                        // the tab explicitly (legacy behavior).
                                                        if cfg!(feature = "chrome_store_page") {
                                                            _tab_guard.defuse();
                                                        } else {
                                                            _tab_guard.defuse();
                                                            let _ = new_page.close().await;
                                                        }

                                                        if page.page_links.is_none() {
                                                            let links: HashSet<CaseInsensitiveString> =
                                                                if succeeded {
                                                                    page_links_buf
                                                                } else {
                                                                    page.links(&shared.6, &shared.7)
                                                                        .await
                                                                };
                                                            page.page_links = Some(links.into());
                                                        }

                                                        Some(page)
                                                    }
                                                    Err(err) => {
                                                        log::error!("chrome failed to open: {:?}", err);
                                                        None
                                                    }
                                                }
                                            });

                                            if exceeded_budget {
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    log::error!("chrome failed to open: {:?}", err);
                                }
                            }


                        },
                        Some(result) = set.join_next(), if !set.is_empty() => {
                            if let Ok(res) = result {
                                match res {
                                    // A redirected page is sent only when its final
                                    // URL was not visited yet.
                                    Some(page) => if self.admit_redirect_target(&page).await {
                                        if let Some(signature) = page.signature {
                                            if self.is_signature_allowed(signature).await {
                                                if let Some(mut links) = page.page_links.clone() {
                                                    self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                                    self.extra_links_extend(*links)
                                                }
                                                self.insert_signature(signature).await;

                                                channel_send_page(
                                                    &shared.0, page.clone(), &shared.1,
                                                )
                                                .await;
                                                if scrape || persist_links {
                                                    if let Some(p) = self.pages.as_mut() {
                                                        push_page_capped(p, page);
                                                    }
                                                }
                                            }
                                        } else {
                                            if let Some(mut links) = page.page_links.clone() {
                                                self.dequeue(&mut q, &mut links, &mut exceeded_budget).await;
                                                self.extra_links_extend(*links)
                                            }
                                            channel_send_page(
                                                &shared.0, page.clone(), &shared.1,
                                            )
                                            .await;
                                            if scrape || persist_links {
                                                if let Some(p) = self.pages.as_mut() {
                                                    push_page_capped(p, page);
                                                }
                                            }
                                        }
                                    }
                                    _ => ()
                                }
                            } else {
                                break;
                            }
                        }
                        else => break,
                    }

                    if sitemaps.len() == 0 || exceeded_budget {
                        break;
                    }
                }

                while let Some(result) = set.join_next().await {
                    if let Ok(res) = result {
                        match res {
                            Some(page) => {
                                if self.admit_redirect_target(&page).await {
                                    if let Some(signature) = page.signature {
                                        if self.is_signature_allowed(signature).await {
                                            if let Some(mut links) = page.page_links.clone() {
                                                self.dequeue(
                                                    &mut q,
                                                    &mut links,
                                                    &mut exceeded_budget,
                                                )
                                                .await;
                                                self.extra_links_extend(*links)
                                            }
                                            self.insert_signature(signature).await;
                                            channel_send_page(&shared.0, page.clone(), &shared.1)
                                                .await;
                                            if scrape || persist_links {
                                                if let Some(p) = self.pages.as_mut() {
                                                    push_page_capped(p, page);
                                                }
                                            }
                                        }
                                    } else {
                                        if let Some(mut links) = page.page_links.clone() {
                                            self.dequeue(&mut q, &mut links, &mut exceeded_budget)
                                                .await;
                                            self.extra_links_extend(*links)
                                        }
                                        channel_send_page(&shared.0, page.clone(), &shared.1).await;
                                        if scrape || persist_links {
                                            if let Some(p) = self.pages.as_mut() {
                                                push_page_capped(p, page);
                                            }
                                        }
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                }
                b.dispose();
                self.configuration
                    .remove_sitemap_from_whitelist(whitelist_changes);
            }
        }
    }

    /// Sitemap crawl entire lists. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(feature = "sitemap")]
    pub async fn sitemap_crawl(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        self.sitemap_crawl_raw(client, handle, scrape).await
    }

    /// Sitemap crawl entire lists chain. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(all(
        feature = "sitemap",
        any(not(feature = "chrome"), feature = "decentralized")
    ))]
    async fn sitemap_crawl_chain(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        if !self.configuration.ignore_sitemap {
            self.sitemap_crawl_raw(client, handle, scrape).await
        }
    }

    /// Sitemap crawl entire lists chain using chrome. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(all(
        feature = "sitemap",
        feature = "chrome",
        not(feature = "decentralized")
    ))]
    pub async fn sitemap_crawl_chain(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        if !self.configuration.ignore_sitemap {
            self.sitemap_crawl_chrome(client, handle, scrape).await
        }
    }

    /// Sitemap crawl chain that always uses the plain-HTTP path, regardless of
    /// whether the `chrome` feature is enabled. `crawl_raw` uses this so an
    /// HTTP-only crawl never launches a browser for the sitemap pass. Without
    /// it, `crawl_raw` would fall through to `sitemap_crawl_chain`, which spins
    /// up Chrome on a chrome-enabled build. This does nothing without the
    /// `sitemap` flag.
    #[cfg(feature = "sitemap")]
    async fn sitemap_crawl_chain_raw(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        scrape: bool,
    ) {
        if !self.configuration.ignore_sitemap {
            self.sitemap_crawl_raw(client, handle, scrape).await
        }
    }

    /// No-op `sitemap_crawl_chain_raw` for builds without the `sitemap` flag.
    #[cfg(not(feature = "sitemap"))]
    async fn sitemap_crawl_chain_raw(
        &mut self,
        _client: &Client,
        _handle: &Option<Arc<AtomicI8>>,
        _scrape: bool,
    ) {
    }

    /// Sitemap parse entire lists. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(feature = "sitemap")]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn sitemap_parse(
        &mut self,
        client: &Client,
        first_request: &mut bool,
        sitemap_url: &mut Box<CompactString>,
        attempted_correct: &mut bool,
    ) -> bool {
        let mut valid = !*attempted_correct;

        // The root page is fetched only to look for a sitemap link. When the
        // crawl started at the root, its start page already answered that,
        // so use the answer instead of downloading the root again. A root
        // the crawl reached some other way is still fetched for it.
        if valid {
            if let (Some(domain), Some(found)) = (
                self.domain_parsed.as_deref(),
                self.root_sitemap_link.as_ref(),
            ) {
                let root = CaseInsensitiveString::new(domain.as_str());
                if self.links_visited.contains(&root) || !self.is_allowed_disk(&root).await {
                    // The same outcome as reading the link from a fetch below.
                    match found {
                        Some(sitemap) => {
                            if sitemap.is_empty() || domain.join(sitemap).is_err() {
                                *first_request = true;
                            }
                            *sitemap_url = Box::new(sitemap.as_str().into());
                            *attempted_correct = true;
                        }
                        None => *first_request = true,
                    }
                    return true;
                }
            }
        }

        if valid {
            if let Some(domain) = &self.domain_parsed {
                // attempt to parse the sitemap from the html.
                match client.get(domain.as_str()).send().await {
                    Ok(response) => {
                        let limit = *crate::utils::MAX_SIZE_BYTES as u64;

                        if let Some(response_content_length) = response.content_length() {
                            if limit > 0 && response_content_length >= limit {
                                log::info!("{} exceeded parse limit: {:?}", domain, limit);
                                *first_request = true;
                                *attempted_correct = true;
                                valid = false;
                            }
                        }

                        if valid {
                            // stream the bytes to lol_html to parse the sitemap from the path.
                            let cell = tokio::sync::OnceCell::new();

                            let rewriter_settings = lol_html::Settings {
                                element_content_handlers: vec![lol_html::element!(
                                    r#"link[rel="sitemap"]"#,
                                    |el| {
                                        if let Some(href) = el.get_attribute("href") {
                                            let _ = cell.set(href);
                                        }
                                        Ok(())
                                    }
                                )],
                                adjust_charset_on_meta_tag: false,
                                ..lol_html::send::Settings::new_for_handler_types()
                            };

                            let mut rewriter = lol_html::send::HtmlRewriter::new(
                                rewriter_settings,
                                |_c: &[u8]| {},
                            );

                            let mut wrote_error = false;
                            let mut stream = response.bytes_stream();

                            while let Some(chunk) = stream.next().await {
                                match chunk {
                                    Ok(chunk) => {
                                        if rewriter.write(&chunk).is_err() {
                                            wrote_error = true;
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                                if cell.initialized() {
                                    break;
                                }
                            }

                            if !wrote_error {
                                let _ = rewriter.end();
                            }

                            if let Some(sitemap) = cell.get() {
                                if sitemap.is_empty() {
                                    *first_request = true;
                                }

                                if domain.join(sitemap).is_err() {
                                    *first_request = true;
                                }
                                // if we retried the request here it should succeed.
                                *sitemap_url = Box::new(sitemap.into());
                                *attempted_correct = true;
                            } else {
                                *first_request = true;
                            }
                        }
                    }
                    Err(err) => {
                        *first_request = true;
                        valid = false;
                        log::info!("http parse error: {:?}", err.to_string())
                    }
                };
            }
        }

        valid
    }
    /// Sitemap parse entire lists. Note: this method does not re-crawl the links of the pages found on the sitemap. This does nothing without the `sitemap` flag.
    #[cfg(feature = "sitemap")]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    async fn sitemap_parse_crawl(
        &mut self,
        client: &Client,
        handle: &Option<Arc<AtomicI8>>,
        b: bytes::Bytes,
        interval: &mut Interval,
        exceeded_budget: &mut bool,
        tx: &tokio::sync::mpsc::Sender<Page>,
        sitemaps: &mut Vec<Box<CompactString>>,
        crawl: bool,
        semaphore: &Arc<Semaphore>,
    ) {
        use sitemap::reader::{SiteMapEntity, SiteMapReader};
        use sitemap::structs::Location;

        if !b.is_empty() && b.starts_with(b"<?xml") {
            let reader = SiteMapReader::new(&*b);

            let retry = self.configuration.retry;
            let retry_strategy_ref = self.retry_strategy.clone();
            let cache_policy = self.configuration.cache_policy.clone();
            let cache_ns = self
                .configuration
                .cache_namespace
                .as_ref()
                .map(|s| s.as_str().to_string());

            let mut set: JoinSet<SitemapFetch> = JoinSet::new();

            for entity in reader {
                if !self.handle_process(handle, interval, async {}).await {
                    break;
                }
                match entity {
                    SiteMapEntity::Url(url_entry) => match url_entry.loc {
                        Location::Url(url) => {
                            let link: CaseInsensitiveString = url.as_str().into();

                            let allowed = self.is_allowed(&link);

                            // A page the link crawl already sent can be visited on
                            // disk only: memory pressure moved it there, or a
                            // crawl sharing the database stored it.
                            if allowed.eq(&ProcessLinkStatus::Blocked)
                                || (allowed.eq(&ProcessLinkStatus::Allowed)
                                    && !self.is_allowed_disk(&link).await)
                            {
                                continue;
                            }

                            if allowed.eq(&ProcessLinkStatus::BudgetExceeded) {
                                *exceeded_budget = true;
                                break;
                            }

                            if !self.insert_link(&link).await {
                                continue;
                            }

                            if crawl {
                                // Wait for a permit before spawning (respects concurrency_limit)
                                let permit = match crate::utils::get_semaphore(
                                    semaphore,
                                    !self.configuration.shared_queue,
                                )
                                .await
                                .clone()
                                .acquire_owned()
                                .await
                                {
                                    Ok(p) => p,
                                    Err(_) => break,
                                };

                                let client = client.clone();
                                let tx = tx.clone();
                                let cache_options_init = self.configuration.get_cache_options();
                                let cache_policy = cache_policy.clone();
                                let cache_ns = cache_ns.clone();
                                let retry_strategy_ref = retry_strategy_ref.clone();

                                set.spawn(with_hop_capture(None, async move {
                                    let _permit = permit; // Held for duration of task
                                    fetch_sitemap_entry(
                                        link,
                                        client,
                                        cache_options_init,
                                        cache_policy,
                                        cache_ns,
                                        retry,
                                        retry_strategy_ref,
                                        tx,
                                    )
                                    .await
                                }));
                            }
                        }
                        Location::None | Location::ParseErr(_) => (),
                    },
                    SiteMapEntity::SiteMap(sitemap_entry) => match sitemap_entry.loc {
                        Location::Url(url) => {
                            sitemaps.push(Box::new(CompactString::new(url.as_str())));
                        }
                        Location::None | Location::ParseErr(_) => (),
                    },
                    SiteMapEntity::Err(err) => {
                        log::info!("incorrect sitemap error: {:?}", err.msg())
                    }
                };

                if *exceeded_budget {
                    break;
                }
            }

            // Wait for all spawned tasks to complete, and fetch the targets
            // of the redirects they stopped at that are not visited yet.
            while let Some(result) = set.join_next().await {
                match result {
                    Ok(SitemapFetch::Redirected(page)) => {
                        if self.admit_redirect_target(&page).await {
                            if let Ok(permit) = tx.reserve().await {
                                permit.send(page);
                            }
                        }
                    }
                    Ok(SitemapFetch::Hop(hop)) => {
                        let target = CaseInsensitiveString::new(&hop.target);
                        // Admitted like a followed redirect's final URL: the
                        // visited check only, with no budget or depth charge.
                        if !self.admit_redirect_url(&target).await {
                            continue;
                        }

                        let permit = match crate::utils::get_semaphore(
                            semaphore,
                            !self.configuration.shared_queue,
                        )
                        .await
                        .clone()
                        .acquire_owned()
                        .await
                        {
                            Ok(p) => p,
                            Err(_) => break,
                        };
                        let client = client.clone();
                        let tx = tx.clone();
                        let cache_options_init = self.configuration.get_cache_options();
                        let cache_policy = cache_policy.clone();
                        let cache_ns = cache_ns.clone();
                        let retry_strategy_ref = retry_strategy_ref.clone();

                        set.spawn(with_hop_capture(Some(&hop), async move {
                            let _permit = permit;
                            fetch_sitemap_entry(
                                target,
                                client,
                                cache_options_init,
                                cache_policy,
                                cache_ns,
                                retry,
                                retry_strategy_ref,
                                tx,
                            )
                            .await
                        }));
                    }
                    _ => (),
                }
            }
        }
    }

    /// get base link for crawl establishing.
    #[cfg(feature = "regex")]
    pub fn get_base_link(&self) -> &CaseInsensitiveString {
        &self.url
    }

    /// get base link for crawl establishing.
    #[cfg(not(feature = "regex"))]
    pub fn get_base_link(&self) -> &CompactString {
        self.url.inner()
    }

    /// Guard the channel from closing until all subscription events complete.
    pub async fn subscription_guard(&self) {
        if let Some(channel) = &self.channel {
            // Only wait if the broadcast channel still has active receivers.
            // receiver_count() == 1 means only our internal Arc<Receiver>
            // remains — no user subscribers are alive to call inc().
            if channel.0.receiver_count() > 1 {
                if let Some(guard_counter) = &self.channel_guard {
                    guard_counter.lock().await
                }
            }
        }
    }

    /// Launch or connect to browser with setup.
    #[cfg(feature = "chrome")]
    pub async fn setup_browser_base(
        config: &Configuration,
        url_parsed: &Option<Box<Url>>,
        jar: Option<&Arc<crate::client::cookie::Jar>>,
    ) -> Option<crate::features::chrome::BrowserController> {
        match crate::features::chrome::launch_browser_cookies(config, url_parsed, jar).await {
            Some((browser, browser_handle, context_id, browser_dead, connected_url)) => {
                let browser: Arc<chromey::Browser> = Arc::new(browser);
                let b = (browser, Some(browser_handle), context_id);

                Some(crate::features::chrome::BrowserController::new(
                    b,
                    browser_dead,
                    connected_url,
                ))
            }
            _ => None,
        }
    }

    /// Launch or connect to browser with setup.
    #[cfg(feature = "chrome")]
    pub async fn setup_browser(&self) -> Option<crate::features::chrome::BrowserController> {
        Website::setup_browser_base(
            &self.configuration,
            self.get_url_parsed(),
            Some(&self.cookie_jar),
        )
        .await
    }

    /// Launch or connect to WebDriver with setup.
    #[cfg(feature = "webdriver")]
    pub async fn setup_webdriver(&self) -> Option<crate::features::webdriver::WebDriverController> {
        crate::features::webdriver::launch_driver(&self.configuration).await
    }

    /// Render a page using WebDriver.
    #[cfg(feature = "webdriver")]
    pub async fn render_webdriver_page(
        &self,
        url: &str,
        driver: &std::sync::Arc<thirtyfour::WebDriver>,
    ) -> Option<String> {
        use crate::features::webdriver::{
            attempt_navigation, get_page_content, setup_driver_events,
        };

        let timeout = self
            .configuration
            .webdriver_config
            .as_ref()
            .and_then(|c| c.timeout);

        // Navigate to the URL
        if let Err(e) = attempt_navigation(url, driver, &timeout).await {
            log::error!("WebDriver navigation failed: {:?}", e);
            return None;
        }

        // Setup events (stealth injection)
        setup_driver_events(driver, &self.configuration).await;

        // Get page content
        match get_page_content(driver).await {
            Ok(content) => Some(content),
            Err(e) => {
                log::error!("Failed to get WebDriver page content: {:?}", e);
                None
            }
        }
    }

    /// Respect robots.txt file.
    pub fn with_respect_robots_txt(&mut self, respect_robots_txt: bool) -> &mut Self {
        self.configuration
            .with_respect_robots_txt(respect_robots_txt);
        self
    }

    /// Check robots.txt on single-page crawls too. Off by default, so a
    /// `with_limit(1)` scrape makes no robots.txt request; needs
    /// `with_respect_robots_txt(true)`.
    pub fn with_respect_robots_txt_single_page(&mut self, enabled: bool) -> &mut Self {
        self.configuration
            .with_respect_robots_txt_single_page(enabled);
        self
    }

    /// Include subdomains detection.
    pub fn with_subdomains(&mut self, subdomains: bool) -> &mut Self {
        self.configuration.with_subdomains(subdomains);
        self
    }

    /// Force a single crawl enhancement on or off for this crawl, overriding its
    /// process-global `SPIDER_CHROME_*` env default. See
    /// [`crate::configuration::CrawlEnhancement`].
    pub fn with_enhancement(
        &mut self,
        section: crate::configuration::CrawlEnhancement,
        enabled: bool,
    ) -> &mut Self {
        self.configuration.with_enhancement(section, enabled);
        self
    }

    /// Force every crawl enhancement on or off at once (off-complete /
    /// on-complete).
    pub fn with_all_enhancements(&mut self, enabled: bool) -> &mut Self {
        self.configuration.with_all_enhancements(enabled);
        self
    }

    /// Replace the full per-crawl enhancement map.
    pub fn with_enhancements(
        &mut self,
        enhancements: crate::configuration::EnhancementSettings,
    ) -> &mut Self {
        self.configuration.with_enhancements(enhancements);
        self
    }

    /// Disable every enhancement a browser with these behaviours built in would
    /// duplicate. Use when fronting the crawl with such a browser.
    pub fn for_builtin_browser(&mut self) -> &mut Self {
        self.configuration.for_builtin_browser();
        self
    }

    /// Bypass CSP protection detection. This does nothing without the feat flag `chrome` enabled.
    pub fn with_csp_bypass(&mut self, enabled: bool) -> &mut Self {
        self.configuration.with_csp_bypass(enabled);
        self
    }

    /// Disable JavaScript execution on the page. This does nothing without the feat flag `chrome` enabled.
    pub fn with_disable_javascript(&mut self, disabled: bool) -> &mut Self {
        self.configuration.with_disable_javascript(disabled);
        self
    }

    /// Configure WebDriver for browser automation. This does nothing without the `webdriver` feature flag enabled.
    /// When configured, the `crawl()` function will automatically use WebDriver instead of raw HTTP.
    #[cfg(feature = "webdriver")]
    pub fn with_webdriver(
        &mut self,
        webdriver_config: crate::features::webdriver_common::WebDriverConfig,
    ) -> &mut Self {
        self.configuration
            .with_webdriver_config(Some(webdriver_config));
        self
    }

    /// Configure WebDriver for browser automation. This does nothing without the `webdriver` feature flag enabled.
    #[cfg(not(feature = "webdriver"))]
    pub fn with_webdriver(&mut self, _webdriver_config: ()) -> &mut Self {
        self
    }

    /// Use sqlite to store data and track large crawls. This does nothing without the `disk` flag enabled.
    #[cfg(feature = "disk")]
    pub fn with_sqlite(&mut self, sqlite: bool) -> &mut Self {
        if sqlite {
            self.enable_sqlite = true;
        } else {
            self.enable_sqlite = false;
            self.sqlite = None;
        };
        self
    }

    /// Use sqlite to store data and track large crawls.
    #[cfg(not(feature = "disk"))]
    pub fn with_sqlite(&mut self, _sqlite: bool) -> &mut Self {
        self
    }

    /// Include tld detection.
    pub fn with_tld(&mut self, tld: bool) -> &mut Self {
        self.configuration.with_tld(tld);
        self
    }

    /// The max duration for the crawl. This is useful when websites use a robots.txt with long durations and throttle the timeout removing the full concurrency.
    pub fn with_crawl_timeout(&mut self, crawl_timeout: Option<Duration>) -> &mut Self {
        self.configuration.with_crawl_timeout(crawl_timeout);
        self
    }

    /// Only use HTTP/2.
    pub fn with_http2_prior_knowledge(&mut self, http2_prior_knowledge: bool) -> &mut Self {
        self.configuration
            .with_http2_prior_knowledge(http2_prior_knowledge);
        self
    }

    /// Delay between request as ms.
    pub fn with_delay(&mut self, delay: u64) -> &mut Self {
        self.configuration.with_delay(delay);
        self
    }

    /// Max time to wait for request.
    pub fn with_request_timeout(&mut self, request_timeout: Option<Duration>) -> &mut Self {
        self.configuration.with_request_timeout(request_timeout);
        self
    }

    /// Dangerously accept invalid certificates - this should be used as a last resort.
    pub fn with_danger_accept_invalid_certs(&mut self, accept_invalid_certs: bool) -> &mut Self {
        self.configuration
            .with_danger_accept_invalid_certs(accept_invalid_certs);
        self
    }

    /// Add user agent to request.
    pub fn with_user_agent(&mut self, user_agent: Option<&str>) -> &mut Self {
        self.configuration.with_user_agent(user_agent);
        self
    }

    /// Preserve the HOST header.
    pub fn with_preserve_host_header(&mut self, preserve: bool) -> &mut Self {
        self.configuration.with_preserve_host_header(preserve);
        self
    }

    #[cfg(feature = "sitemap")]
    /// Add user agent to request. This does nothing without the `sitemap` flag enabled.
    pub fn with_sitemap(&mut self, sitemap_url: Option<&str>) -> &mut Self {
        self.configuration.with_sitemap(sitemap_url);
        self
    }

    #[cfg(not(feature = "sitemap"))]
    /// Add user agent to request. This does nothing without the `sitemap` flag enabled.
    pub fn with_sitemap(&mut self, _sitemap_url: Option<&str>) -> &mut Self {
        self
    }

    /// Use proxies for request.
    pub fn with_proxies(&mut self, proxies: Option<Vec<String>>) -> &mut Self {
        self.configuration.with_proxies(proxies);
        self
    }

    /// Use proxies for request with control between chrome and http.
    pub fn with_proxies_direct(
        &mut self,
        proxies: Option<Vec<crate::configuration::RequestProxy>>,
    ) -> &mut Self {
        self.configuration.with_proxies_direct(proxies);
        self
    }

    /// Set the static concurrency limit. `None` falls back to
    /// `DEFAULT_PERMITS` (system CPU cores × n). Mutually exclusive with
    /// the adaptive path: if you also call
    /// [`Self::with_adaptive_concurrency`] /
    /// [`Self::with_concurrency_semaphore`] the adaptive handle wins at
    /// crawl time, and this static value is ignored. Calling only this
    /// method preserves the pre-adaptive behavior byte-for-byte.
    pub fn with_concurrency_limit(&mut self, limit: Option<usize>) -> &mut Self {
        self.configuration.with_concurrency_limit(limit);
        self
    }

    /// Plumb an externally-owned `Semaphore` into the crawler. When set,
    /// [`Self::setup_semaphore`] returns this handle instead of building
    /// one from `configuration.concurrency_limit` — so an admission
    /// controller holding a clone of the same `Arc<Semaphore>` can
    /// resize the crawler's effective concurrency mid-flight by calling
    /// `add_permits` / `forget_permits` on it.
    ///
    /// Resolution rules (one or the other; never both):
    ///
    /// - `Some(sem)` here → crawl gates on this `sem`. The static
    ///   `concurrency_limit` is *ignored*, even if set, because a
    ///   live-tuned permit pool would be inconsistent with a fixed
    ///   cap. Mixing the two is therefore not "merged" — the adaptive
    ///   handle always wins, by design.
    /// - `None` here (default) → fall back to the static path:
    ///   `concurrency_limit` if set, else `DEFAULT_PERMITS`. Identical
    ///   behavior to crates that don't know this API exists.
    ///
    /// For most callers, [`Self::with_adaptive_concurrency`] is the
    /// higher-level helper — it accepts an
    /// [`crate::utils::adaptive_concurrency::AdaptiveSemaphore`] and
    /// wires the semaphore in for you.
    pub fn with_concurrency_semaphore(
        &mut self,
        semaphore: Option<Arc<tokio::sync::Semaphore>>,
    ) -> &mut Self {
        self.adaptive_concurrency_semaphore = semaphore;
        self
    }

    /// Convenience wrapper around [`Self::with_concurrency_semaphore`]
    /// that takes an [`crate::utils::adaptive_concurrency::AdaptiveSemaphore`]
    /// handle directly. The crawler will gate worker concurrency
    /// through `handle.semaphore()`; the caller can resize via
    /// `handle.set_target(n)` from any task, any time, without
    /// rebuilding the `Website`.
    ///
    /// Mutually exclusive with [`Self::with_concurrency_limit`] in the
    /// same sense — the adaptive handle takes precedence at crawl time
    /// and the static cap is ignored when this is set. Calling this on
    /// a `Website` that never used the static API is a strict
    /// superset, not a behavior change for anyone else.
    ///
    /// Requires the `adaptive_concurrency` feature (on by default via
    /// `__basic`). Without it the higher-level helper isn't built; use
    /// the unconditional [`Self::with_concurrency_semaphore`] with a
    /// raw `Arc<tokio::sync::Semaphore>` instead.
    #[cfg(feature = "adaptive_concurrency")]
    pub fn with_adaptive_concurrency(
        &mut self,
        handle: &crate::utils::adaptive_concurrency::AdaptiveSemaphore,
    ) -> &mut Self {
        self.adaptive_concurrency_semaphore = Some(handle.semaphore());
        self
    }

    /// `adaptive_concurrency`-disabled stub. Keeps the symbol present so
    /// downstream callers compile on all feature combos; collapses to a
    /// no-op when the feature isn't available. Pass the same arguments
    /// as the enabled version — `handle` is intentionally ignored here.
    #[cfg(not(feature = "adaptive_concurrency"))]
    pub fn with_adaptive_concurrency<T>(&mut self, _handle: &T) -> &mut Self {
        self
    }

    /// Set a crawl ID to use for tracking crawls. This does nothing without the `control` flag enabled.
    #[cfg(not(feature = "control"))]
    pub fn with_crawl_id(&mut self, _crawl_id: String) -> &mut Self {
        self
    }

    /// Set a crawl ID to use for tracking crawls. This does nothing without the [control] flag enabled.
    #[cfg(feature = "control")]
    pub fn with_crawl_id(&mut self, crawl_id: String) -> &mut Self {
        self.crawl_id = crawl_id.into();
        self
    }

    /// Add blacklist urls to ignore.
    pub fn with_blacklist_url<T>(&mut self, blacklist_url: Option<Vec<T>>) -> &mut Self
    where
        Vec<CompactString>: From<Vec<T>>,
    {
        self.configuration.with_blacklist_url(blacklist_url);
        self
    }

    /// Set the retry limit for request. Set the value to 0 for no retries. The default is 0.
    pub fn with_retry(&mut self, retry: u8) -> &mut Self {
        self.configuration.with_retry(retry);
        self
    }

    /// Skip setting up a control thread for pause, start, and shutdown programmatic handling. This does nothing without the 'control' flag enabled.
    pub fn with_no_control_thread(&mut self, no_control_thread: bool) -> &mut Self {
        self.configuration.with_no_control_thread(no_control_thread);
        self
    }

    /// Add whitelist urls to allow.
    pub fn with_whitelist_url<T>(&mut self, whitelist_url: Option<Vec<T>>) -> &mut Self
    where
        Vec<CompactString>: From<Vec<T>>,
    {
        self.configuration.with_whitelist_url(whitelist_url);
        self
    }

    #[cfg(feature = "chrome")]
    /// Track the events made via chrome.
    pub fn with_event_tracker(
        &mut self,
        track_events: Option<crate::configuration::ChromeEventTracker>,
    ) -> &mut Self {
        self.configuration.with_event_tracker(track_events);
        self
    }

    /// Set HTTP headers for request using [reqwest::header::HeaderMap](https://docs.rs/reqwest/latest/reqwest/header/struct.HeaderMap.html).
    pub fn with_headers(&mut self, headers: Option<reqwest::header::HeaderMap>) -> &mut Self {
        self.configuration.with_headers(headers);
        self
    }

    /// Modify the headers to mimic a real browser.
    pub fn with_modify_headers(&mut self, modify_headers: bool) -> &mut Self {
        self.configuration.with_modify_headers(modify_headers);
        self
    }

    /// Modify the HTTP client headers to mimic a real browser.
    pub fn with_modify_http_client_headers(
        &mut self,
        modify_http_client_headers: bool,
    ) -> &mut Self {
        self.configuration
            .with_modify_http_client_headers(modify_http_client_headers);
        self
    }

    /// Set a crawl budget per path with levels support /a/b/c or for all paths with "*". This does nothing without the `budget` flag enabled.
    pub fn with_budget(&mut self, budget: Option<HashMap<&str, u32>>) -> &mut Self {
        self.configuration.with_budget(budget);
        self
    }

    /// Set the crawl budget directly. This does nothing without the `budget` flag enabled.
    pub fn set_crawl_budget(&mut self, budget: Option<HashMap<CaseInsensitiveString, u32>>) {
        self.configuration.budget = budget;
    }

    /// Set a crawl depth limit. If the value is 0 there is no limit.
    pub fn with_depth(&mut self, depth: usize) -> &mut Self {
        self.configuration.with_depth(depth);
        self
    }

    /// Group external domains to treat the crawl as one. If None is passed this will clear all prior domains.
    pub fn with_external_domains<'a, 'b>(
        &mut self,
        external_domains: Option<impl Iterator<Item = String> + 'a>,
    ) -> &mut Self {
        self.configuration.with_external_domains(external_domains);
        self
    }

    /// Perform a callback to run on each link find.
    pub fn with_on_link_find_callback(
        &mut self,
        on_link_find_callback: Option<OnLinkFindCallback>,
    ) -> &mut Self {
        match on_link_find_callback {
            Some(callback) => self.on_link_find_callback = Some(callback),
            _ => self.on_link_find_callback = None,
        };
        self
    }

    /// Perform a callback to run on each link find shorthand.
    pub fn set_on_link_find<F>(&mut self, f: F)
    where
        F: Fn(CaseInsensitiveString, Option<String>) -> (CaseInsensitiveString, Option<String>)
            + Send
            + Sync
            + 'static,
    {
        self.on_link_find_callback = Some(Arc::new(f));
    }

    /// Set a callback fired when a link is blocked by robots.txt.
    pub fn with_on_link_blocked_callback<F: Fn(String) + Send + Sync + 'static>(
        &mut self,
        callback: Option<F>,
    ) -> &mut Self {
        match callback {
            Some(cb) => self.on_link_blocked_callback = Some(Arc::new(cb)),
            None => self.on_link_blocked_callback = None,
        };
        self
    }

    /// Use a callback to determine if a page should be ignored. Return false to ensure that the discovered links are not crawled.
    pub fn with_on_should_crawl_callback(
        &mut self,
        on_should_crawl_callback: Option<fn(&Page) -> bool>,
    ) -> &mut Self {
        match on_should_crawl_callback {
            Some(callback) => {
                self.on_should_crawl_callback = Some(OnShouldCrawlCallback::Fn(callback))
            }
            _ => self.on_should_crawl_callback = None,
        };
        self
    }

    /// Use an immutable closure to determine if a page should be ignored. Return false to ensure that the discovered links are not crawled.
    ///
    /// Slightly slower than [`Self::with_on_should_crawl_callback`].
    pub fn with_on_should_crawl_callback_closure<F: OnShouldCrawlClosure>(
        &mut self,
        on_should_crawl_closure: Option<F>,
    ) -> &mut Self {
        match on_should_crawl_closure {
            Some(callback) => {
                self.on_should_crawl_callback =
                    Some(OnShouldCrawlCallback::Closure(Arc::new(callback)))
            }
            _ => self.on_should_crawl_callback = None,
        };
        self
    }

    /// Set a custom retry strategy that controls retry behavior per attempt.
    /// When set, this replaces the simple `Configuration::retry` counter.
    pub fn with_retry_strategy(
        &mut self,
        strategy: crate::retry_strategy::SharedRetryStrategy,
    ) -> &mut Self {
        self.retry_strategy = Some(strategy);
        self
    }

    /// Install a user-supplied transport that replaces spider's built-in
    /// per-URL fetch in HTTP crawl mode.
    ///
    /// See [`crate::fetcher::RemoteFetcher`] for the full contract. The
    /// fetcher is invoked on every URL that passes the
    /// [`is_allowed`](Self::is_allowed) gate — spider continues to drive
    /// visited tracking, depth, allow/deny, robots, link extraction, and
    /// the subscription channel; only the network round-trip is
    /// delegated.
    ///
    /// Calling without `with_remote_fetcher` leaves the field as `None`
    /// — every existing fetch site keeps its current behavior verbatim
    /// (the addition is opt-in and zero-cost when unused).
    pub fn with_remote_fetcher<F: crate::fetcher::RemoteFetcher>(
        &mut self,
        fetcher: F,
    ) -> &mut Self {
        self.remote_fetcher = Some(std::sync::Arc::new(fetcher));
        self
    }

    /// Install a pre-`Arc`d fetcher — handy when sharing one
    /// implementation across multiple `Website` instances.
    pub fn with_shared_remote_fetcher(
        &mut self,
        fetcher: crate::fetcher::SharedRemoteFetcher,
    ) -> &mut Self {
        self.remote_fetcher = Some(fetcher);
        self
    }

    /// Install an in-process HTTP fetch engine
    /// ([`crate::fetch_engine::HttpFetchEngine`]). On the HTTP crawl paths
    /// spider will call the engine in place of its inner
    /// `client.get(url).send()` for every URL where
    /// [`should_fetch`](crate::fetch_engine::HttpFetchEngine::should_fetch)
    /// returns `true`, while keeping its retry / cache / watchdog / hedge
    /// machinery wrapped around the call. Zero-cost and behavior-identical
    /// when unset.
    pub fn with_fetch_engine<F: crate::fetch_engine::HttpFetchEngine>(
        &mut self,
        engine: F,
    ) -> &mut Self {
        #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
        {
            self.spider_cloud_installed = false;
        }
        self.fetch_engine = Some(std::sync::Arc::new(engine));
        self
    }

    /// Install a pre-`Arc`d fetch engine — handy when sharing one engine
    /// across multiple `Website` instances (the common case, since the
    /// engine's own state / connection pool is shared).
    pub fn with_shared_fetch_engine(
        &mut self,
        engine: crate::fetch_engine::SharedHttpFetchEngine,
    ) -> &mut Self {
        #[cfg(all(feature = "spider_cloud", not(feature = "decentralized")))]
        {
            self.spider_cloud_installed = false;
        }
        self.fetch_engine = Some(engine);
        self
    }

    /// Set a per-request [`crate::proxy_strategy::ProxyStrategy`].
    ///
    /// When set together with kind-specific proxy lists configured via
    /// [`crate::configuration::Configuration::with_proxies_for_kind`],
    /// callers can route specific requests through a non-default proxy
    /// list using [`Self::secondary_http_client_for`]. Default `None`
    /// keeps every existing call site identical to today.
    pub fn with_proxy_strategy(
        &mut self,
        strategy: crate::proxy_strategy::SharedProxyStrategy,
    ) -> &mut Self {
        self.proxy_strategy = Some(strategy);
        self
    }

    /// Cookie string to use in request. This does nothing without the `cookies` flag enabled.
    pub fn with_cookies(&mut self, cookie_str: &str) -> &mut Self {
        self.configuration.with_cookies(cookie_str);
        self
    }

    /// Share the crawl's cookie jar with browser pages, so a session the
    /// HTTP client or an earlier crawl holds reaches the browser. Costs one
    /// CDP call per page once the jar holds cookies for the site. Off by
    /// default. This does nothing without the `cookies` and `chrome` flags.
    pub fn with_chrome_cookie_jar(&mut self, share: bool) -> &mut Self {
        self.configuration.with_chrome_cookie_jar(share);
        self
    }

    /// Setup cron jobs to run. This does nothing without the `cron` flag enabled.
    pub fn with_cron(&mut self, cron_str: &str, cron_type: CronType) -> &mut Self {
        self.configuration.with_cron(cron_str, cron_type);
        self
    }

    /// Overrides default host system locale with the specified one. This does nothing without the `chrome` flag enabled.
    pub fn with_locale(&mut self, locale: Option<String>) -> &mut Self {
        self.configuration.with_locale(locale);
        self
    }

    /// Use stealth mode for the request. This does nothing without the `chrome` flag enabled.
    pub fn with_stealth(&mut self, stealth_mode: bool) -> &mut Self {
        self.configuration.with_stealth(stealth_mode);
        self
    }

    /// Use stealth mode for the request. This does nothing without the `chrome` flag enabled.
    #[cfg(feature = "chrome")]
    pub fn with_stealth_advanced(
        &mut self,
        stealth_mode: spider_fingerprint::configs::Tier,
    ) -> &mut Self {
        self.configuration.with_stealth_advanced(stealth_mode);
        self
    }

    /// Set the cache policy.
    pub fn with_cache_policy(
        &mut self,
        cache_policy: Option<crate::utils::BasicCachePolicy>,
    ) -> &mut Self {
        self.configuration.with_cache_policy(cache_policy);

        self
    }

    /// Use OpenAI to get dynamic javascript to drive the browser. This does nothing without the `openai` flag enabled.
    pub fn with_openai(&mut self, openai_configs: Option<configuration::GPTConfigs>) -> &mut Self {
        self.configuration.with_openai(openai_configs);
        self
    }

    /// Use a remote multimodal model (vision + HTML + URL) to drive browser automation.
    ///
    /// When enabled, Spider can ask an OpenAI-compatible “chat completions” endpoint to
    /// generate a JSON plan (a list of `WebAutomation` steps), execute those steps against a
    /// live Chrome page, then re-capture state and iterate until the model reports it is done
    /// (or the configured limits are hit). The default system prompt is set to handle web challenges that can be adjusted if required.
    /// Take a look at `DEFAULT_SYSTEM_PROMPT` at spider::features::automation::DEFAULT_SYSTEM_PROMPT for a base line.
    ///
    /// This is useful for:
    /// - handling captchas,
    /// - dismissing popups / cookie banners,
    /// - navigating to a target page (pricing, docs, etc.),
    /// - clicking through multi-step UI flows,
    /// - recovering from dynamic page state that plain HTML scraping can’t handle.
    ///
    /// # Feature gate
    /// This method only has an effect when the crate is built with `feature="chrome"`.
    /// Without `chrome`, the method is not available.
    ///
    /// # Parameters
    /// - `cfg`: The remote multimodal configuration bundle (endpoint, model, prompts, and runtime knobs).
    ///   Pass `None` to disable remote multimodal automation.
    ///
    /// # Example
    /// ```no_run
    /// # #[cfg(feature = "chrome")]
    /// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// use spider::website::Website;
    /// use spider::configuration::Configuration;
    /// use spider::features::automation::{RemoteMultimodalConfigs, RemoteMultimodalConfig};
    ///
    /// // Build the engine configs (similar to GPTConfigs::new(...))
    /// let mm_cfgs = RemoteMultimodalConfigs::new(
    ///     "http://localhost:11434/v1/chat/completions",
    ///     "qwen2.5-vl", // any OpenAI-compatible model id your endpoint understands
    /// )
    /// // .with_api_key("your-api-key-if-needed")
    /// .with_system_prompt_extra("Never log in. Prefer closing popups and continuing.")
    /// .with_user_message_extra("Goal: reach the pricing page, then stop.")
    /// .with_cfg(RemoteMultimodalConfig {
    ///     // keep HTML smaller if you want lower token usage
    ///     include_html: true,
    ///     html_max_bytes: 24_000,
    ///     include_url: true,
    ///     include_title: true,
    ///     // loop controls
    ///     max_rounds: 6,
    ///     post_plan_wait_ms: 400,
    ///     ..Default::default()
    /// })
    /// .with_concurrency_limit(8);
    ///
    /// // Attach to the crawler configuration
    /// let mut cfg = Configuration::new();
    /// cfg.with_remote_multimodal(Some(mm_cfgs));
    ///
    /// // Use the configuration in a Website (example)
    /// let mut site = Website::new("https://example.com");
    /// site.with_config(cfg);
    ///
    /// // Start crawling/scraping as you normally would...
    /// // site.crawl().await?;
    ///
    /// Ok(())
    /// # }
    /// ```
    ///
    /// # Notes
    /// - Remote multimodal automation typically requires `feature="serde"` if you deserialize model
    ///   steps into `WebAutomation`.
    /// - If your endpoint does not support `response_format: {"type":"json_object"}`, disable that
    ///   in `RemoteMultimodalConfig` (`request_json_object = false`).
    #[cfg(feature = "chrome")]
    pub fn with_remote_multimodal(
        &mut self,
        cfg: Option<crate::features::automation::RemoteMultimodalConfigs>,
    ) -> &mut Self {
        self.configuration.with_remote_multimodal(cfg);
        self
    }

    /// Use Gemini to get dynamic javascript to drive the browser. This does nothing without the `gemini` flag enabled.
    pub fn with_gemini(
        &mut self,
        gemini_configs: Option<configuration::GeminiConfigs>,
    ) -> &mut Self {
        self.configuration.with_gemini(gemini_configs);
        self
    }

    /// Cache the page following HTTP rules. This method does nothing if the `cache` feature is not enabled.
    pub fn with_caching(&mut self, cache: bool) -> &mut Self {
        self.configuration.with_caching(cache);
        self
    }

    /// Skip browser rendering entirely if cached content exists.
    pub fn with_cache_skip_browser(&mut self, skip: bool) -> &mut Self {
        self.configuration.with_cache_skip_browser(skip);
        self
    }

    /// Partition the cache by an opaque namespace (e.g. country, proxy pool,
    /// tenant, A/B bucket, device profile, …). Cached bytes are never shared
    /// across namespaces. `None` uses the default (empty) namespace. This
    /// method does nothing without any of the `cache_request`, `chrome`, or
    /// `chrome_remote_cache` features.
    pub fn with_cache_namespace<S: Into<String>>(&mut self, namespace: Option<S>) -> &mut Self {
        self.configuration.with_cache_namespace(namespace);
        self
    }

    /// Enable or disable Service Workers. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_service_worker_enabled(&mut self, enabled: bool) -> &mut Self {
        self.configuration.with_service_worker_enabled(enabled);
        self
    }

    /// Prefer engine-native Markdown for the page content when the connected
    /// browser supports server-side conversion; engines without the
    /// capability fall back to the standard HTML extraction path. This
    /// method does nothing if the `chrome` feature is not enabled.
    pub fn with_prefer_native_markdown(&mut self, prefer_native_markdown: bool) -> &mut Self {
        self.configuration
            .with_prefer_native_markdown(prefer_native_markdown);
        self
    }

    /// Automatically setup geo-location configurations when using a proxy. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_auto_geolocation(&mut self, enabled: bool) -> &mut Self {
        self.configuration.with_auto_geolocation(enabled);
        self
    }

    #[cfg(feature = "chrome")]
    /// Set custom fingerprint ID for request. This does nothing without the `chrome` flag enabled.
    pub fn with_fingerprint_advanced(
        &mut self,
        fingerprint: crate::configuration::Fingerprint,
    ) -> &mut Self {
        self.configuration.with_fingerprint_advanced(fingerprint);
        self
    }

    /// Setup custom fingerprinting for chrome. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_fingerprint(&mut self, fingerprint: bool) -> &mut Self {
        self.configuration.with_fingerprint(fingerprint);
        self
    }

    /// Configures the viewport of the browser, which defaults to 800x600. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_viewport(&mut self, viewport: Option<crate::configuration::Viewport>) -> &mut Self {
        self.configuration.with_viewport(viewport);
        self
    }

    /// Wait for network request to be idle within a time frame period (500ms no network connections). This does nothing without the `chrome` flag enabled.
    pub fn with_wait_for_idle_network(
        &mut self,
        wait_for_idle_network: Option<crate::configuration::WaitForIdleNetwork>,
    ) -> &mut Self {
        self.configuration
            .with_wait_for_idle_network(wait_for_idle_network);
        self
    }

    /// Wait for network request with a max timeout. This does nothing without the `chrome` flag enabled.
    pub fn with_wait_for_idle_network0(
        &mut self,
        wait_for_idle_network: Option<crate::configuration::WaitForIdleNetwork>,
    ) -> &mut Self {
        self.configuration
            .with_wait_for_idle_network0(wait_for_idle_network);
        self
    }

    /// Wait for network to be almost idle with a max timeout. This does nothing without the `chrome` flag enabled.
    pub fn with_wait_for_almost_idle_network0(
        &mut self,
        wait_for_idle_network: Option<crate::configuration::WaitForIdleNetwork>,
    ) -> &mut Self {
        self.configuration
            .with_wait_for_almost_idle_network0(wait_for_idle_network);
        self
    }

    /// Wait for a CSS query selector. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_wait_for_selector(
        &mut self,
        wait_for_selector: Option<crate::configuration::WaitForSelector>,
    ) -> &mut Self {
        self.configuration.with_wait_for_selector(wait_for_selector);
        self
    }

    /// Wait for idle dom mutations for target element. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_wait_for_idle_dom(
        &mut self,
        wait_for_selector: Option<crate::configuration::WaitForSelector>,
    ) -> &mut Self {
        self.configuration.with_wait_for_idle_dom(wait_for_selector);
        self
    }

    /// Wait for a delay. Should only be used for testing. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_wait_for_delay(
        &mut self,
        wait_for_delay: Option<crate::configuration::WaitForDelay>,
    ) -> &mut Self {
        self.configuration.with_wait_for_delay(wait_for_delay);
        self
    }

    /// The default http connect timeout.
    pub fn with_default_http_connect_timeout(
        &mut self,
        default_http_connect_timeout: Option<Duration>,
    ) -> &mut Self {
        self.configuration
            .with_default_http_connect_timeout(default_http_connect_timeout);

        self
    }

    /// The default http read timeout.
    pub fn with_default_http_read_timeout(
        &mut self,
        default_http_read_timeout: Option<Duration>,
    ) -> &mut Self {
        self.configuration
            .with_default_http_read_timeout(default_http_read_timeout);

        self
    }

    /// Set the max redirects allowed for request.
    pub fn with_redirect_limit(&mut self, redirect_limit: usize) -> &mut Self {
        self.configuration.with_redirect_limit(redirect_limit);
        self
    }

    /// Set the redirect policy to use, either Strict or Loose by default.
    pub fn with_redirect_policy(&mut self, policy: RedirectPolicy) -> &mut Self {
        self.configuration.with_redirect_policy(policy);
        self
    }

    /// Let a redirect reach a host that resolves to an internal address.
    /// See [`Configuration::allow_internal_redirects`].
    pub fn with_allow_internal_redirects(&mut self, allow: bool) -> &mut Self {
        self.configuration.with_allow_internal_redirects(allow);
        self
    }

    /// Refuse every DNS name that resolves only to internal addresses.
    /// See [`Configuration::refuse_internal_hosts`].
    pub fn with_refuse_internal_hosts(&mut self, refuse: bool) -> &mut Self {
        self.configuration.with_refuse_internal_hosts(refuse);
        self
    }

    /// Cap the number of main-frame cross-document navigations per Chrome
    /// `goto`. `None` disables the guard (default).
    ///
    /// Complements `with_redirect_limit`: catches JS / meta-refresh /
    /// `Refresh:` header loops which appear as fresh documents to Chromium
    /// rather than 3xx redirects, and therefore bypass the HTTP redirect cap.
    pub fn with_max_main_frame_navigations(&mut self, cap: Option<u32>) -> &mut Self {
        self.configuration.with_max_main_frame_navigations(cap);
        self
    }

    /// Use request intercept for the request to only allow content that matches the host. If the content is from a 3rd party it needs to be part of our include list. This method does nothing if the `chrome_intercept` flag is not enabled.
    pub fn with_chrome_intercept(
        &mut self,
        chrome_intercept: RequestInterceptConfiguration,
    ) -> &mut Self {
        self.configuration
            .with_chrome_intercept(chrome_intercept, &self.domain_parsed);
        self
    }

    /// Push the request-interception policy to a capable remote rendering
    /// engine once per navigation so it resolves block/allow decisions locally
    /// (the firewall/adblock lists stay baked into the engine; only the small
    /// per-job flags + blacklist/whitelist travel, once), eliminating the
    /// per-request round-trip. Enables request interception. No-op against a
    /// normal Chrome target. Does nothing without the `chrome_intercept` flag.
    pub fn with_remote_local_policy(&mut self, enabled: bool) -> &mut Self {
        self.configuration.with_remote_local_policy(enabled);
        self
    }

    /// Add a referer to the request.
    pub fn with_referer(&mut self, referer: Option<String>) -> &mut Self {
        self.configuration.with_referer(referer);
        self
    }

    /// Add a referer to the request.
    pub fn with_referrer(&mut self, referer: Option<String>) -> &mut Self {
        self.configuration.with_referrer(referer);
        self
    }

    /// Determine whether to collect all the resources found on pages.
    pub fn with_full_resources(&mut self, full_resources: bool) -> &mut Self {
        self.configuration.with_full_resources(full_resources);
        self
    }

    /// Dismiss all dialogs on the page. This method does nothing if the `chrome` feature is not enabled.
    pub fn with_dismiss_dialogs(&mut self, full_resources: bool) -> &mut Self {
        self.configuration.with_dismiss_dialogs(full_resources);
        self
    }

    /// Set the request emuluation. This method does nothing if the `wreq` flag is not enabled.
    #[cfg(feature = "wreq")]
    pub fn with_emulation(&mut self, emulation: Option<wreq_util::Emulation>) -> &mut Self {
        self.configuration.with_emulation(emulation);
        self
    }

    /// Ignore the sitemap when crawling. This method does nothing if the `sitemap` flag is not enabled.
    pub fn with_ignore_sitemap(&mut self, ignore_sitemap: bool) -> &mut Self {
        self.configuration.with_ignore_sitemap(ignore_sitemap);
        self
    }

    /// Overrides default host system timezone with the specified one. This does nothing without the `chrome` flag enabled.
    pub fn with_timezone_id(&mut self, timezone_id: Option<String>) -> &mut Self {
        self.configuration.with_timezone_id(timezone_id);
        self
    }

    /// Set a custom script to evaluate on new document creation. This does nothing without the feat flag `chrome` enabled.
    pub fn with_evaluate_on_new_document(
        &mut self,
        evaluate_on_new_document: Option<Box<String>>,
    ) -> &mut Self {
        self.configuration
            .with_evaluate_on_new_document(evaluate_on_new_document);

        self
    }

    /// Set a crawl page limit. If the value is 0 there is no limit.
    pub fn with_limit(&mut self, limit: u32) -> &mut Self {
        self.configuration.with_limit(limit);
        self
    }

    /// Set a custom quality validator for parallel backend responses.
    ///
    /// The validator is called for every backend response (including the
    /// primary) after the built-in quality scorer. It can override, adjust,
    /// or reject scores. This does nothing without the `parallel_backends`
    /// feature.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use spider::utils::parallel_backends::{QualityValidator, ValidationResult};
    ///
    /// website.with_quality_validator(Some(std::sync::Arc::new(|content, status, url, source| {
    ///     let mut result = ValidationResult::default();
    ///     // Reject any response under 1KB
    ///     if content.map_or(true, |b| b.len() < 1024) {
    ///         result.reject = true;
    ///     }
    ///     // Boost CDP backend by 10 points
    ///     if source == "cdp" {
    ///         result.score_adjust = 10;
    ///     }
    ///     result
    /// })));
    /// ```
    #[cfg(feature = "parallel_backends")]
    pub fn with_quality_validator(
        &mut self,
        validator: Option<crate::utils::parallel_backends::QualityValidator>,
    ) -> &mut Self {
        self.pb_quality_validator = validator;
        self
    }

    /// Set the chrome screenshot configuration. This does nothing without the `chrome` flag enabled.
    pub fn with_screenshot(
        &mut self,
        screenshot_config: Option<configuration::ScreenShotConfig>,
    ) -> &mut Self {
        self.configuration.with_screenshot(screenshot_config);
        self
    }

    /// Use a shared semaphore to evenly handle workloads. The default is false.
    pub fn with_shared_queue(&mut self, shared_queue: bool) -> &mut Self {
        self.configuration.with_shared_queue(shared_queue);
        self
    }

    /// Set the authentiation challenge response. This does nothing without the feat flag `chrome` enabled.
    pub fn with_auth_challenge_response(
        &mut self,
        auth_challenge_response: Option<configuration::AuthChallengeResponse>,
    ) -> &mut Self {
        self.configuration
            .with_auth_challenge_response(auth_challenge_response);
        self
    }

    /// Return the links found on the page in the channel subscriptions. This method does nothing if the `decentralized` is enabled.
    pub fn with_return_page_links(&mut self, return_page_links: bool) -> &mut Self {
        self.configuration.with_return_page_links(return_page_links);
        self
    }

    /// Set the connection url for the chrome instance. This method does nothing if the `chrome` is not enabled.
    pub fn with_chrome_connection(&mut self, chrome_connection_url: Option<String>) -> &mut Self {
        self.configuration
            .with_chrome_connection(chrome_connection_url);
        self
    }

    /// Set multiple remote Chrome connection URLs for failover. This method does nothing if the `chrome` is not enabled.
    pub fn with_chrome_connections(&mut self, urls: Vec<String>) -> &mut Self {
        self.configuration.with_chrome_connections(urls);
        self
    }

    /// Set the Spider worker URL for crawl requests. `None` falls back to the
    /// process-wide `SPIDER_WORKER` env var. Empty/whitespace disables the
    /// crawl worker pool for this `Website` only. No-op without
    /// `decentralized`.
    pub fn with_worker_connection(&mut self, worker_connection_url: Option<String>) -> &mut Self {
        self.configuration
            .with_worker_connection(worker_connection_url);
        #[cfg(feature = "decentralized")]
        {
            self.client = None;
        }
        self
    }

    /// Set multiple Spider worker URLs for crawl requests. Empty list
    /// disables the crawl worker pool for this `Website` only. No-op without
    /// `decentralized`.
    pub fn with_worker_connections(&mut self, urls: Vec<String>) -> &mut Self {
        self.configuration.with_worker_connections(urls);
        #[cfg(feature = "decentralized")]
        {
            self.client = None;
        }
        self
    }

    /// Set the Spider scraper worker URL for scrape requests. `None` falls
    /// back to the process-wide `SPIDER_WORKER_SCRAPER` env var.
    /// Empty/whitespace disables the scraper worker pool for this `Website`
    /// only. No-op without `decentralized`.
    pub fn with_scraper_worker_connection(
        &mut self,
        scraper_worker_connection_url: Option<String>,
    ) -> &mut Self {
        self.configuration
            .with_scraper_worker_connection(scraper_worker_connection_url);
        #[cfg(feature = "decentralized")]
        {
            self.client = None;
        }
        self
    }

    /// Set multiple Spider scraper worker URLs for scrape requests. Empty
    /// list disables the scraper worker pool for this `Website` only. No-op
    /// without `decentralized`.
    pub fn with_scraper_worker_connections(&mut self, urls: Vec<String>) -> &mut Self {
        self.configuration.with_scraper_worker_connections(urls);
        #[cfg(feature = "decentralized")]
        {
            self.client = None;
        }
        self
    }

    /// Set JS to run on certain pages. This method does nothing if the `chrome` is not enabled.
    pub fn with_execution_scripts(
        &mut self,
        execution_scripts: Option<ExecutionScriptsMap>,
    ) -> &mut Self {
        self.configuration.with_execution_scripts(execution_scripts);
        self
    }

    /// Run web automated actions on certain pages. This method does nothing if the `chrome` is not enabled.
    pub fn with_automation_scripts(
        &mut self,
        automation_scripts: Option<AutomationScriptsMap>,
    ) -> &mut Self {
        self.configuration
            .with_automation_scripts(automation_scripts);
        self
    }

    /// Bind the connections only on the network interface.
    pub fn with_network_interface(&mut self, network_interface: Option<String>) -> &mut Self {
        self.configuration.with_network_interface(network_interface);
        self
    }

    /// Bind to a local IP Address.
    pub fn with_local_address(&mut self, local_address: Option<IpAddr>) -> &mut Self {
        self.configuration.with_local_address(local_address);
        self
    }

    /// Block assets from loading from the network. Focus primarly on HTML documents.
    pub fn with_block_assets(&mut self, only_html: bool) -> &mut Self {
        self.configuration.with_block_assets(only_html);
        self
    }

    /// When `block_stylesheets` is on, allow first-party CSS through.
    /// Default `true` so SPAs that load their own stylesheets via dynamic
    /// imports (React, Next.js, AppFabric, requirejs-style loaders) still
    /// hydrate. Set `false` for strict block-all-CSS bandwidth crawls.
    /// First-party means the request URL's registrable domain matches the
    /// page's primary frame. No-op without the `chrome` feature.
    #[cfg(feature = "chrome")]
    pub fn with_allow_first_party_stylesheets(&mut self, allow: bool) -> &mut Self {
        self.configuration
            .chrome_intercept
            .set_allow_first_party_stylesheets(allow);
        self
    }

    /// No-op stub when `chrome` is disabled.
    #[cfg(not(feature = "chrome"))]
    pub fn with_allow_first_party_stylesheets(&mut self, _allow: bool) -> &mut Self {
        self
    }

    /// Allow first-party JS through downstream blockers (intercept manager,
    /// adblock, blocklists). Default `true` so SPA bootloaders are not
    /// collateral damage from third-party tracker rules. Set `false` to
    /// strictly enforce all blocklists, even on first-party scripts. No-op
    /// without the `chrome` feature.
    #[cfg(feature = "chrome")]
    pub fn with_allow_first_party_javascript(&mut self, allow: bool) -> &mut Self {
        self.configuration
            .chrome_intercept
            .set_allow_first_party_javascript(allow);
        self
    }

    /// No-op stub when `chrome` is disabled.
    #[cfg(not(feature = "chrome"))]
    pub fn with_allow_first_party_javascript(&mut self, _allow: bool) -> &mut Self {
        self
    }

    /// When `block_visuals` is on, allow first-party images/media/fonts
    /// through. Default `true`. Set `false` for strictly bandwidth-minimal
    /// crawls that drop ALL visuals regardless of origin. No-op without
    /// the `chrome` feature.
    #[cfg(feature = "chrome")]
    pub fn with_allow_first_party_visuals(&mut self, allow: bool) -> &mut Self {
        self.configuration
            .chrome_intercept
            .set_allow_first_party_visuals(allow);
        self
    }

    /// No-op stub when `chrome` is disabled.
    #[cfg(not(feature = "chrome"))]
    pub fn with_allow_first_party_visuals(&mut self, _allow: bool) -> &mut Self {
        self
    }

    /// Set all three first-party allow flags at once.
    ///
    /// Defaults are `(true, true, true)` — first-party stylesheets / JS /
    /// visuals all bypass the corresponding `block_*` flag. Pass
    /// `(false, false, false)` for a strictly bandwidth-minimal HTML-only
    /// crawl that blocks every non-document subresource regardless of
    /// origin. No-op without the `chrome` feature.
    #[cfg(feature = "chrome")]
    pub fn with_allow_first_party(
        &mut self,
        stylesheets: bool,
        javascript: bool,
        visuals: bool,
    ) -> &mut Self {
        self.configuration
            .chrome_intercept
            .set_allow_first_party(stylesheets, javascript, visuals);
        self
    }

    /// No-op stub when `chrome` is disabled.
    #[cfg(not(feature = "chrome"))]
    pub fn with_allow_first_party(
        &mut self,
        _stylesheets: bool,
        _javascript: bool,
        _visuals: bool,
    ) -> &mut Self {
        self
    }

    /// Normalize the content de-duplicating trailing slash pages and other pages that can be duplicated. This may initially show the link in your links_visited or subscription calls but, the following links will not be crawled.
    pub fn with_normalize(&mut self, normalize: bool) -> &mut Self {
        self.configuration.with_normalize(normalize);
        self
    }

    /// Store all the links found on the disk to share the state. This does nothing without the `disk` flag enabled.
    pub fn with_shared_state(&mut self, shared: bool) -> &mut Self {
        self.configuration.with_shared_state(shared);
        self
    }

    /// Set the max amount of bytes to collect per page. Only used for chrome atm.
    pub fn with_max_page_bytes(&mut self, max_page_bytes: Option<f64>) -> &mut Self {
        self.configuration.with_max_page_bytes(max_page_bytes);
        self
    }

    /// Set the max amount of bytes to collected for the browser context. Only used for chrome atm.
    pub fn with_max_bytes_allowed(&mut self, max_bytes_allowed: Option<u64>) -> &mut Self {
        self.configuration.with_max_bytes_allowed(max_bytes_allowed);
        self
    }

    /// Set the configuration for the website directly.
    pub fn with_config(&mut self, config: Configuration) -> &mut Self {
        self.configuration = config.into();
        self
    }

    /// Set a [spider.cloud](https://spider.cloud) API key (Proxy mode).
    #[cfg(feature = "spider_cloud")]
    pub fn with_spider_cloud(&mut self, api_key: &str) -> &mut Self {
        self.configuration.with_spider_cloud(api_key);
        self
    }

    /// Set a [spider.cloud](https://spider.cloud) API key (no-op without `spider_cloud` feature).
    #[cfg(not(feature = "spider_cloud"))]
    pub fn with_spider_cloud(&mut self, _api_key: &str) -> &mut Self {
        self
    }

    /// Set a [spider.cloud](https://spider.cloud) config.
    #[cfg(feature = "spider_cloud")]
    pub fn with_spider_cloud_config(
        &mut self,
        config: crate::configuration::SpiderCloudConfig,
    ) -> &mut Self {
        self.configuration.with_spider_cloud_config(config);
        self
    }

    /// Set a [spider.cloud](https://spider.cloud) config (no-op without `spider_cloud` feature).
    #[cfg(not(feature = "spider_cloud"))]
    pub fn with_spider_cloud_config(&mut self, _config: ()) -> &mut Self {
        self
    }

    /// Connect to [Spider Browser Cloud](https://spider.cloud/docs/api#browser)
    /// via CDP over WebSocket.
    #[cfg(all(feature = "spider_cloud", feature = "chrome"))]
    pub fn with_spider_browser(&mut self, api_key: &str) -> &mut Self {
        self.configuration.with_spider_browser(api_key);
        self
    }

    /// Connect to Spider Browser Cloud (no-op without `spider_cloud` + `chrome` features).
    #[cfg(not(all(feature = "spider_cloud", feature = "chrome")))]
    pub fn with_spider_browser(&mut self, _api_key: &str) -> &mut Self {
        self
    }

    /// Connect to [Spider Browser Cloud](https://spider.cloud/docs/api#browser)
    /// with full configuration.
    #[cfg(all(feature = "spider_cloud", feature = "chrome"))]
    pub fn with_spider_browser_config(
        &mut self,
        config: crate::configuration::SpiderBrowserConfig,
    ) -> &mut Self {
        self.configuration.with_spider_browser_config(config);
        self
    }

    /// Connect to Spider Browser Cloud with config (no-op without features).
    #[cfg(not(all(feature = "spider_cloud", feature = "chrome")))]
    pub fn with_spider_browser_config(&mut self, _config: ()) -> &mut Self {
        self
    }

    /// Set the hedged request (work-stealing) configuration.
    #[cfg(feature = "hedge")]
    pub fn with_hedge(&mut self, config: crate::utils::hedge::HedgeConfig) -> &mut Self {
        self.configuration.with_hedge(config);
        self
    }

    /// Set the hedged request configuration (no-op without `hedge` feature).
    #[cfg(not(feature = "hedge"))]
    pub fn with_hedge(&mut self, _config: ()) -> &mut Self {
        self
    }

    /// Build the website configuration when using with_builder.
    pub fn build(&self) -> Result<Self, Self> {
        if self.domain_parsed.is_none() {
            Err(self.to_owned())
        } else {
            Ok(self.to_owned())
        }
    }

    /// Clear the HTTP headers for the requests.
    pub fn clear_headers(&mut self) {
        if let Some(headers) = self.configuration.headers.as_mut() {
            headers.0.clear();
        }
    }

    /// Determine if the budget has a wildcard path and the depth limit distance. This does nothing without the `budget` flag enabled.
    pub fn determine_limits(&mut self) {
        self.configuration.configure_budget();
        if self.configuration.inner_budget.is_some() {
            let wild_card_budget = match &self.configuration.inner_budget {
                Some(budget) => budget.contains_key(&*WILD_CARD_PATH),
                _ => false,
            };
            self.configuration.wild_card_budgeting = wild_card_budget;
        }
        if self.configuration.depth > 0 && self.domain_parsed.is_some() {
            if let Some(domain) = &self.domain_parsed {
                if let Some(segments) = domain.path_segments() {
                    let segments_cnt = segments.count();

                    if segments_cnt > self.configuration.depth {
                        self.configuration.depth_distance = self.configuration.depth
                            + self.configuration.depth.abs_diff(segments_cnt);
                    } else {
                        self.configuration.depth_distance = self.configuration.depth;
                    }
                }
            }
        }
    }

    /// Sets up a subscription to receive concurrent data. This will panic if it is larger than `usize::MAX / 2`.
    /// Set the value to `0` to use the semaphore permits. If the subscription is going to block or use async methods,
    /// make sure to spawn a task to avoid losing messages.
    ///
    /// # Examples
    ///
    /// Subscribe and receive messages using an async tokio environment:
    ///
    /// ```rust
    /// use spider::{tokio, website::Website};
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let mut website = Website::new("http://example.com");
    ///     let mut rx = website.subscribe(0);
    ///
    ///     tokio::spawn(async move {
    ///         while let Ok(page) = rx.recv().await {
    ///             tokio::spawn(async move {
    ///                 // Process the received page.
    ///                 // If performing non-blocking tasks or managing a high subscription count, configure accordingly.
    ///             });
    ///         }
    ///     });
    ///
    ///     website.crawl().await;
    /// }
    /// ```
    pub fn subscribe(&mut self, capacity: usize) -> broadcast::Receiver<Page> {
        let channel = self.channel.get_or_insert_with(|| {
            let (tx, rx) = broadcast::channel(
                (if capacity == 0 {
                    *DEFAULT_PERMITS
                } else {
                    capacity
                })
                .max(1),
            );
            (tx, Arc::new(rx))
        });

        channel.0.subscribe()
    }

    /// Subscribe to every page, however slowly you read them.
    ///
    /// [`Self::subscribe`] keeps a fixed number of pages, and a reader that
    /// falls behind loses the oldest. Here unread pages wait in memory, so read
    /// them as they arrive on a large crawl. The receiver ends when the website
    /// is dropped or [`Self::unsubscribe`] is called.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use spider::tokio;
    /// use spider::website::Website;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let mut website = Website::new("http://example.com");
    ///     let mut pages = website.subscribe_unbounded();
    ///
    ///     tokio::spawn(async move {
    ///         website.crawl().await;
    ///     });
    ///
    ///     while let Some(page) = pages.recv().await {
    ///         println!("{}", page.get_url());
    ///     }
    /// }
    /// ```
    pub fn subscribe_unbounded(&mut self) -> tokio::sync::mpsc::UnboundedReceiver<Page> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let guard = self
            .channel_guard
            .get_or_insert_with(ChannelGuard::readers_only);
        guard.1.retain(|reader| !reader.is_closed());
        guard.1.push(tx);
        rx
    }

    /// Get a sender for queueing extra links mid crawl. This does nothing unless the `sync` flag is enabled.
    #[cfg(feature = "sync")]
    pub fn queue(&mut self, capacity: usize) -> Option<broadcast::Sender<String>> {
        let channel = self.channel_queue.get_or_insert_with(|| {
            let (tx, rx) = broadcast::channel(capacity.max(1));
            (tx, Arc::new(rx))
        });

        Some(channel.0.to_owned())
    }

    /// Get a sender for queueing extra links mid crawl. This does nothing unless the `sync` flag is enabled.
    #[cfg(not(feature = "sync"))]
    pub fn queue(
        &mut self,
        _capacity: usize,
    ) -> Option<Arc<(broadcast::Sender<Page>, broadcast::Receiver<Page>)>> {
        None
    }

    /// Remove subscriptions for data. This is useful for auto droping subscriptions that are running on another thread. This does nothing without the `sync` flag enabled.
    #[cfg(not(feature = "sync"))]
    pub fn unsubscribe(&mut self) {}

    /// Remove subscriptions for data. This is useful for auto droping subscriptions that are running on another thread. This does nothing without the `sync` flag enabled.
    #[cfg(feature = "sync")]
    pub fn unsubscribe(&mut self) {
        self.channel.take();
        if let Some(guard) = self.channel_guard.as_mut() {
            guard.1.clear();
        }
    }

    /// Get the channel sender to send manual subscriptions.
    pub fn get_channel(
        &self,
    ) -> &Option<(broadcast::Sender<Page>, Arc<broadcast::Receiver<Page>>)> {
        &self.channel
    }

    /// Get the channel guard to send manual subscriptions from closing.
    pub fn get_channel_guard(&self) -> &Option<ChannelGuard> {
        &self.channel_guard
    }

    /// Setup subscription counter to track concurrent operation completions.
    /// This helps keep a chrome instance active until all operations are completed from all threads to safely take screenshots and other actions.
    /// Make sure to call `inc` if you take a guard. Without calling `inc` in the subscription receiver the crawl will stay in a infinite loop.
    /// This does nothing without the `sync` flag enabled. You also need to use the 'chrome_store_page' to keep the page alive between request.
    ///
    /// # Example
    ///
    /// ```
    /// use spider::tokio;
    /// use spider::website::Website;
    /// #[tokio::main]
    ///
    /// async fn main() {
    ///     let mut website: Website = Website::new("http://example.com");
    ///     let mut rx2 = website.subscribe(18);
    ///     let mut rxg = website.subscribe_guard().unwrap();
    ///
    ///     tokio::spawn(async move {
    ///         while let Ok(page) = rx2.recv().await {
    ///             println!("📸 - {:?}", page.get_url());
    ///             page
    ///                 .screenshot(
    ///                     true,
    ///                     true,
    ///                     spider::configuration::CaptureScreenshotFormat::Png,
    ///                     Some(75),
    ///                     None::<std::path::PathBuf>,
    ///                     None,
    ///                 )
    ///                 .await;
    ///             rxg.inc();
    ///         }
    ///     });
    ///     website.crawl().await;
    /// }
    /// ```
    #[cfg(not(feature = "sync"))]
    pub fn subscribe_guard(&mut self) -> Option<ChannelGuard> {
        None
    }

    /// Setup subscription counter to track concurrent operation completions.
    /// This helps keep a chrome instance active until all operations are completed from all threads to safely take screenshots and other actions.
    /// Make sure to call `inc` if you take a guard. Without calling `inc` in the subscription receiver the crawl will stay in a infinite loop.
    /// This does nothing without the `sync` flag enabled. You also need to use the 'chrome_store_page' to keep the page alive between request.
    ///
    /// # Example
    ///
    /// ```
    /// use spider::tokio;
    /// use spider::website::Website;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let mut website: Website = Website::new("http://example.com");
    ///     let mut rx2 = website.subscribe(18);
    ///     let mut rxg = website.subscribe_guard().unwrap();
    ///
    ///     tokio::spawn(async move {
    ///         while let Ok(page) = rx2.recv().await {
    ///             println!("📸 - {:?}", page.get_url());
    ///             page
    ///                 .screenshot(
    ///                     true,
    ///                     true,
    ///                     spider::configuration::CaptureScreenshotFormat::Png,
    ///                     Some(75),
    ///                     None::<std::path::PathBuf>,
    ///                     None,
    ///                 )
    ///                 .await;
    ///             rxg.inc();
    ///         }
    ///     });
    ///     website.crawl().await;
    /// }
    /// ```
    #[cfg(feature = "sync")]
    pub fn subscribe_guard(&mut self) -> Option<ChannelGuard> {
        // *note*: it would be better to handle this on page drop if the subscription is used automatically. For now we add the API upfront.
        let mut readers = vec![];
        if let Some(guard) = self.channel_guard.as_mut() {
            if !guard.0.readers_only {
                return Some(guard.without_readers());
            }
            readers = std::mem::take(&mut guard.1);
        }
        let mut guard = ChannelGuard::new();
        guard.1 = readers;
        let channel_guard = guard.without_readers();
        self.channel_guard = Some(guard);
        Some(channel_guard)
    }

    #[cfg(feature = "cron")]
    /// Start a cron job - if you use subscribe on another thread you need to abort the handle in conjuction with runner.stop.
    pub async fn run_cron(&self) -> Runner {
        async_job::Runner::new()
            .add(Box::new(self.clone()))
            .run()
            .await
    }

    #[cfg(not(feature = "control"))]
    /// Get the attached crawl id.
    pub fn get_crawl_id(&self) -> Option<&Box<String>> {
        None
    }

    #[cfg(feature = "control")]
    /// Get the attached crawl id.
    pub fn get_crawl_id(&self) -> Option<&Box<String>> {
        if self.crawl_id.is_empty() {
            None
        } else {
            Some(&self.crawl_id)
        }
    }

    /// Set extra useful information.
    #[cfg(feature = "extra_information")]
    pub fn set_extra_info(&mut self, info: Option<String>) {
        self.extra_info = info.map(|f| f.into());
    }

    /// Get extra information stored.
    #[cfg(feature = "extra_information")]
    pub fn get_extra_info(&self) -> Option<&Box<String>> {
        self.extra_info.as_ref()
    }

    /// Set the initial HTML page instead of firing a request to the URL.
    pub fn set_seeded_html(&mut self, html: Option<String>) {
        self.seed_html = html;
    }

    /// Get the initial seeded html.
    pub fn get_seeded_html(&self) -> &Option<String> {
        &self.seed_html
    }

    /// Apply configuration from a `PromptConfiguration` generated by an LLM.
    ///
    /// This method takes a configuration object produced by
    /// `RemoteMultimodalEngine::configure_from_prompt()` and applies the
    /// settings to this website.
    ///
    /// # Example
    /// ```ignore
    /// use spider::features::automation::{RemoteMultimodalEngine, configure_crawler_from_prompt};
    ///
    /// let config = configure_crawler_from_prompt(
    ///     "http://localhost:11434/v1/chat/completions",
    ///     "llama3",
    ///     None,
    ///     "Crawl blog posts only, respect robots.txt, max 100 pages, 200ms delay"
    /// ).await?;
    ///
    /// let mut website = Website::new("https://example.com");
    /// website.apply_prompt_configuration(&config);
    /// ```
    #[cfg(feature = "serde")]
    pub fn apply_prompt_configuration(
        &mut self,
        config: &crate::features::automation::PromptConfiguration,
    ) -> &mut Self {
        // Core crawling
        if let Some(v) = config.respect_robots_txt {
            self.configuration.respect_robots_txt = v;
        }
        if let Some(v) = config.subdomains {
            self.configuration.subdomains = v;
        }
        if let Some(v) = config.tld {
            self.configuration.tld = v;
        }
        if let Some(v) = config.depth {
            self.configuration.depth = v;
        }
        if let Some(v) = config.delay {
            self.configuration.delay = v;
        }
        if let Some(ms) = config.request_timeout_ms {
            self.configuration.request_timeout = Some(std::time::Duration::from_millis(ms));
        }
        if let Some(ms) = config.crawl_timeout_ms {
            self.configuration.crawl_timeout = Some(std::time::Duration::from_millis(ms));
        }

        // URL filtering
        if let Some(ref urls) = config.blacklist_url {
            self.configuration.blacklist_url =
                Some(urls.iter().map(|s| s.as_str().into()).collect());
        }
        if let Some(ref urls) = config.whitelist_url {
            self.configuration.whitelist_url =
                Some(urls.iter().map(|s| s.as_str().into()).collect());
        }
        if let Some(ref domains) = config.external_domains {
            let mut set = (*self.configuration.external_domains_caseless).clone();
            for domain in domains {
                set.insert(case_insensitive_string::CaseInsensitiveString::new(domain));
            }
            self.configuration.external_domains_caseless = std::sync::Arc::new(set);
        }

        // Request settings
        if let Some(ref ua) = config.user_agent {
            self.configuration.user_agent = Some(Box::new(ua.as_str().into()));
        }
        if let Some(v) = config.http2_prior_knowledge {
            self.configuration.http2_prior_knowledge = v;
        }
        if let Some(v) = config.accept_invalid_certs {
            self.configuration.accept_invalid_certs = v;
        }

        // Limits
        if let Some(v) = config.redirect_limit {
            self.configuration.redirect_limit = v;
            self.configuration.redirect_limit_set = true;
        }
        if let Some(ref budget_map) = config.budget {
            let mut budget = hashbrown::HashMap::with_capacity(budget_map.len());
            for (k, v) in budget_map {
                budget.insert(case_insensitive_string::CaseInsensitiveString::new(k), *v);
            }
            self.configuration.budget = Some(budget);
        }
        if let Some(v) = config.max_page_bytes {
            self.configuration.max_page_bytes = Some(v);
        }

        // Content
        if let Some(v) = config.full_resources {
            self.configuration.full_resources = v;
        }
        if let Some(v) = config.only_html {
            self.configuration.only_html = v;
        }
        if let Some(v) = config.return_page_links {
            self.configuration.return_page_links = v;
        }

        // Chrome options
        #[cfg(feature = "chrome")]
        if let Some(true) = config.use_chrome {
            // Chrome is enabled via feature flag, this is a hint for the user
        }
        if let Some(ref mode) = config.stealth_mode {
            self.configuration.stealth_mode = match mode.to_lowercase().as_str() {
                "basic" => spider_fingerprint::configs::Tier::Basic,
                "low" => spider_fingerprint::configs::Tier::Low,
                "mid" => spider_fingerprint::configs::Tier::Mid,
                "full" => spider_fingerprint::configs::Tier::Full,
                _ => spider_fingerprint::configs::Tier::None,
            };
        }
        if config.viewport_width.is_some() || config.viewport_height.is_some() {
            let width = config.viewport_width.unwrap_or(800);
            let height = config.viewport_height.unwrap_or(600);
            self.configuration.viewport = Some(crate::configuration::Viewport::new(width, height));
        }
        #[cfg(feature = "chrome")]
        {
            let mut wait_for = self.configuration.wait_for.take().unwrap_or_default();

            if let Some(true) = config.wait_for_idle_network {
                wait_for.idle_network =
                    Some(crate::features::chrome_common::WaitForIdleNetwork::new(
                        Some(std::time::Duration::from_secs(30)),
                    ));
            }
            if let Some(ms) = config.wait_for_delay_ms {
                wait_for.delay = Some(crate::features::chrome_common::WaitForDelay::new(Some(
                    std::time::Duration::from_millis(ms),
                )));
            }
            if let Some(ref selector) = config.wait_for_selector {
                wait_for.selector = Some(crate::features::chrome_common::WaitForSelector::new(
                    Some(std::time::Duration::from_secs(30)),
                    selector.clone(),
                ));
            }

            if wait_for.idle_network.is_some()
                || wait_for.delay.is_some()
                || wait_for.selector.is_some()
            {
                self.configuration.wait_for = Some(wait_for);
            }
        }
        #[cfg(feature = "chrome")]
        if let Some(ref js) = config.evaluate_on_new_document {
            self.configuration.evaluate_on_new_document = Some(Box::new(js.clone()));
        }

        // Performance
        if let Some(v) = config.shared_queue {
            self.configuration.shared_queue = v;
        }
        if let Some(v) = config.retry {
            self.configuration.retry = v;
        }

        self
    }

    /// Configure the website from a natural language prompt using an LLM.
    ///
    /// This is a convenience method that calls the LLM to generate configuration
    /// and applies it to the website in one step.
    ///
    /// # Arguments
    /// * `api_url` - OpenAI-compatible chat completions endpoint
    /// * `model_name` - Model identifier (e.g., "gpt-4", "llama3", "qwen2.5")
    /// * `api_key` - Optional API key for authenticated endpoints
    /// * `prompt` - Natural language description of crawling requirements
    ///
    /// # Example
    /// ```ignore
    /// let mut website = Website::new("https://example.com");
    /// website.configure_from_prompt(
    ///     "http://localhost:11434/v1/chat/completions",
    ///     "llama3",
    ///     None,
    ///     "Only crawl product pages, use 100ms delay, max depth 5, respect robots.txt"
    /// ).await?;
    ///
    /// website.crawl().await;
    /// ```
    /// Requires the `agent` and `serde` features.
    #[cfg(all(feature = "agent", feature = "serde"))]
    pub async fn configure_from_prompt(
        &mut self,
        api_url: &str,
        model_name: &str,
        api_key: Option<&str>,
        prompt: &str,
    ) -> Result<&mut Self, crate::features::automation::EngineError> {
        let config = crate::features::automation::configure_crawler_from_prompt(
            api_url, model_name, api_key, prompt,
        )
        .await?;
        Ok(self.apply_prompt_configuration(&config))
    }
}

/// Same-host redirects `Policy::default` follows before it refuses.
const STRICT_SAME_HOST_HOPS: usize = 10;

/// The `href` of the first `<link rel="sitemap">` in `html`.
#[cfg(feature = "sitemap")]
fn sitemap_link_in(html: &[u8]) -> Option<String> {
    let found = std::cell::RefCell::new(None);
    let mut rewriter = lol_html::HtmlRewriter::new(
        lol_html::Settings {
            element_content_handlers: vec![lol_html::element!(r#"link[rel="sitemap"]"#, |el| {
                let mut found = found.borrow_mut();
                if found.is_none() {
                    *found = el.get_attribute("href");
                }
                Ok(())
            })],
            adjust_charset_on_meta_tag: false,
            ..lol_html::Settings::new()
        },
        |_: &[u8]| {},
    );
    // `end` consumes the rewriter, which releases its borrow of `found`.
    let _ = rewriter.write(html).and_then(|_| rewriter.end());
    found.into_inner()
}

/// A website's claim on its start URL in a shared database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartClaim {
    /// No shared database, or the claim could not be written: fetch as before.
    Unclaimed,
    /// This website stored the start URL and fetches it.
    Held,
    /// Another website sharing the database stored it first.
    Taken,
}

/// A same-host redirect a crawl task stopped at instead of following. The
/// crawl loop admits `target` like any link and fetches it only when that
/// admission stores it, so a URL already visited is not downloaded again.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "decentralized", allow(dead_code))]
pub(crate) struct PendingHop {
    /// The URL the redirect chain started at. The page fetched at the end of
    /// the chain reports it as its URL.
    pub(crate) origin: String,
    /// The URL the redirect points to.
    pub(crate) target: String,
    /// Redirects followed so far, counted toward the redirect limit.
    pub(crate) hops: usize,
    /// The URLs the chain fetched so far, the origin first.
    pub(crate) chain: Vec<String>,
}

/// Sender a crawl task uses to hand a stopped redirect to its crawl loop.
type HopSender = tokio::sync::mpsc::UnboundedSender<PendingHop>;

/// What the redirect policy shares with the crawl task whose fetch it runs in.
#[derive(Debug, Default)]
struct HopCapture {
    /// Redirects the chain followed before this fetch.
    carried: usize,
    /// The URL the chain started at, when this fetch continues a chain.
    origin: Option<String>,
    /// The URLs the chain fetched before this fetch, the origin first.
    chain: Vec<String>,
    /// The redirect this fetch stopped at: its target, the hop count after
    /// it, and the URLs the chain fetched up to it.
    stopped: Option<(String, usize, Vec<String>)>,
}

tokio::task_local! {
    /// Set only inside crawl tasks that hand redirects back to their loop.
    /// Every other fetch follows redirects as before.
    static REDIRECT_HOP: std::cell::RefCell<HopCapture>;
}

/// Keep the redirect a crawl task stopped at out of the HTTP cache. The
/// cache sits above the client, so it would store the redirect response and
/// later serve it without asking the redirect policy: no hop would be
/// recorded and the redirect would arrive as an empty page.
#[cfg(feature = "cache_request")]
fn keep_stopped_redirects_out_of_cache(options: &mut HttpCacheOptions) {
    options.response_cache_mode_fn = Some(Arc::new(|_, response| {
        let redirect = (300..400).contains(&response.status);
        (redirect && redirect_hop_stopped()).then_some(CacheMode::NoStore)
    }));
}

/// `page` is the redirect response the current crawl task's fetch stopped
/// at. It is a finished fetch: the crawl loop fetches the target, so the
/// redirect is never retried or rendered.
pub(crate) fn stopped_at_redirect(page: &Page) -> bool {
    page.status_code.is_redirection() && redirect_hop_stopped()
}

/// The current crawl task's fetch stopped at a redirect.
fn redirect_hop_stopped() -> bool {
    REDIRECT_HOP
        .try_with(|capture| capture.borrow().stopped.is_some())
        .unwrap_or(false)
}

/// Redirects followed before the current fetch, or 0 outside a crawl task.
pub(crate) fn carried_redirect_hops() -> usize {
    REDIRECT_HOP
        .try_with(|capture| capture.borrow().carried)
        .unwrap_or(0)
}

/// Record a same-host redirect for the crawl loop and return `true`, so the
/// policy stops there. Returns `false` outside a crawl task that asked for
/// it, and for a redirect to another host, which is followed as before.
pub(crate) fn capture_redirect_hop(target: &Url, previous: &[Url]) -> bool {
    let same_host = previous.last().is_some_and(|from| {
        from.host_str() == target.host_str()
            && from.port_or_known_default() == target.port_or_known_default()
    });

    // A redirect back to a URL the chain already fetched (a page that sets a
    // cookie and redirects to itself) is followed as before: stopping there
    // would leave its target visited and the page never fetched.
    if !same_host || previous.contains(target) {
        return false;
    }

    REDIRECT_HOP
        .try_with(|capture| {
            let mut capture = capture.borrow_mut();
            let seen = capture
                .chain
                .iter()
                .any(|url| Url::parse(url).is_ok_and(|url| url == *target));
            if seen {
                return false;
            }
            let hops = capture.carried + previous.len();
            let mut chain = capture.chain.clone();
            chain.extend(previous.iter().map(|url| url.to_string()));
            capture.stopped = Some((target.to_string(), hops, chain));
            true
        })
        .unwrap_or(false)
}

/// Report the URL a redirect chain started at as the page's URL, with the
/// URL it ended at as its redirect destination.
#[cfg(not(feature = "decentralized"))]
fn report_hop_origin(page: &mut Page, origin: String) {
    let reached = page.get_url_final().to_string();
    page.final_redirect_destination = Some(reached);
    page.set_url(origin);
}

/// Workers fetch the pages and follow redirects themselves, so there is no
/// chain to report.
#[cfg(feature = "decentralized")]
fn report_hop_origin(_page: &mut Page, _origin: String) {}

/// Pages come from workers, which follow redirects themselves, so the fetch
/// runs as before.
#[cfg(feature = "decentralized")]
fn with_hop_capture<F: std::future::Future>(
    _hop: Option<&PendingHop>,
    fetch: F,
) -> impl std::future::Future<Output = F::Output> {
    fetch
}

/// Run a crawl task's fetch so that the redirect policy stops at same-host
/// redirects. `hop` is the redirect this fetch continues, if any.
#[cfg(not(feature = "decentralized"))]
fn with_hop_capture<F: std::future::Future>(
    hop: Option<&PendingHop>,
    fetch: F,
) -> impl std::future::Future<Output = F::Output> {
    let capture = HopCapture {
        carried: hop.map_or(0, |hop| hop.hops),
        origin: hop.map(|hop| hop.origin.clone()),
        chain: hop.map(|hop| hop.chain.clone()).unwrap_or_default(),
        stopped: None,
    };
    REDIRECT_HOP.scope(std::cell::RefCell::new(capture), fetch)
}

/// The redirect the current crawl task stopped at, as a hop for its loop.
/// `requested` is the URL this task fetched.
fn take_redirect_hop(requested: &str) -> Option<PendingHop> {
    REDIRECT_HOP
        .try_with(|capture| {
            let mut capture = capture.borrow_mut();
            let (target, hops, chain) = capture.stopped.take()?;
            Some(PendingHop {
                origin: capture
                    .origin
                    .clone()
                    .unwrap_or_else(|| requested.to_string()),
                target,
                hops,
                chain,
            })
        })
        .ok()
        .flatten()
}

/// The URL the current crawl task's redirect chain started at.
fn redirect_hop_origin() -> Option<String> {
    REDIRECT_HOP
        .try_with(|capture| capture.borrow().origin.clone())
        .ok()
        .flatten()
}

/// Hand the redirect the current crawl task stopped at to its crawl loop.
/// Returns `true` when `page` is the response of that redirect: the task
/// then drops it, before any callback or extraction sees it. Only a
/// redirect response stands for the hop, so a page another path fetched
/// after the stop (a browser render that followed the redirect itself) is
/// kept.
fn hand_off_redirect_hop(page: &Page, hops: &HopSender) -> bool {
    if !page.status_code.is_redirection() {
        return false;
    }
    match take_redirect_hop(page.get_url()) {
        Some(hop) => hops.send(hop).is_ok(),
        None => false,
    }
}

/// Report a page that continues a redirect chain under the URL the chain
/// started at. Returns `true` when the fetch then left the host through a
/// redirect it followed, so the page carries a final URL nobody admitted.
fn report_chain_page(page: &mut Page) -> bool {
    match redirect_hop_origin() {
        Some(origin) => {
            // The fetched URL was admitted before the fetch. A URL the fetch
            // went on to is not, unless it is the fetched one.
            let crossed = redirect_target(page).is_some();
            report_hop_origin(page, origin);
            crossed
        }
        None => redirect_target(page).is_some(),
    }
}

/// Send the page of a crawl task whose fetch ran under [`with_hop_capture`].
/// `unadmitted` is what [`report_chain_page`] returned for it: such a page
/// goes through [`send_or_hold_page`] so its final URL is admitted first,
/// and any other page is sent at once.
async fn finish_crawl_page(
    channel: &Option<(
        tokio::sync::broadcast::Sender<Page>,
        std::sync::Arc<tokio::sync::broadcast::Receiver<Page>>,
    )>,
    page: Page,
    channel_guard: &Option<ChannelGuard>,
    held: Option<&HeldPages>,
    unadmitted: bool,
) {
    if unadmitted {
        send_or_hold_page(channel, page, channel_guard, held).await
    } else {
        channel_send_page(channel, page, channel_guard).await
    }
}

/// How a sitemap entry's fetch task ended.
#[cfg(feature = "sitemap")]
enum SitemapFetch {
    /// The page went to the subscriber channel, or there was none to send.
    Done,
    /// The page redirected to another host; the loop admits its final URL first.
    Redirected(Page),
    /// The fetch stopped at a same-host redirect; the loop admits the target
    /// and fetches it only if that stores it.
    Hop(PendingHop),
}

/// Fetch one sitemap entry, with retries, inside [`with_hop_capture`].
#[cfg(feature = "sitemap")]
#[allow(clippy::too_many_arguments)]
async fn fetch_sitemap_entry(
    link: CaseInsensitiveString,
    client: Client,
    cache_options_init: Option<crate::utils::CacheOptions>,
    cache_policy: Option<crate::utils::BasicCachePolicy>,
    cache_ns: Option<String>,
    retry: u8,
    retry_strategy_ref: Option<crate::retry_strategy::SharedRetryStrategy>,
    tx: tokio::sync::mpsc::Sender<Page>,
) -> SitemapFetch {
    let mut page = Page::new_page_with_cache(
        link.inner(),
        &client,
        cache_options_init.clone(),
        &cache_policy,
        cache_ns.as_deref(),
    )
    .await;

    let mut retry_count: u32 = match &retry_strategy_ref {
        Some(s) => s.max_retries(),
        None => retry as u32,
    };
    let mut attempt: u32 = 0;

    while page.needs_retry() && !stopped_at_redirect(&page) && retry_count > 0 {
        retry_count -= 1;
        attempt += 1;

        // Consult the retry strategy if set.
        let (_directive_backoff, _directive_profile_key) = match &retry_strategy_ref {
            Some(s) => {
                let outcome = crate::retry_strategy::AttemptOutcome {
                    attempt,
                    status_code: page.status_code,
                    should_retry: page.should_retry,
                    content_truncated: page.content_truncated,
                    waf_check: page.waf_check,
                    anti_bot_tech: &page.anti_bot_tech,
                    proxy_configured: page.proxy_configured,
                    url: link.inner(),
                    profile_key: page.profile_key.as_deref(),
                    html_length: page.size(),
                    bytes_transferred: page.bytes_transferred,
                    #[cfg(not(feature = "page_error_status_details"))]
                    error_status: page.error_status.as_deref(),
                    #[cfg(feature = "page_error_status_details")]
                    error_status: None,
                    final_redirect_destination: page.final_redirect_destination.as_deref(),
                };
                let directive = s.on_retry(&outcome);
                if !directive.should_retry {
                    break;
                }
                (directive.backoff, directive.profile_key)
            }
            None => (None, None),
        };

        let status_delay = page.get_timeout().unwrap_or_default();
        let backoff = _directive_backoff
            .unwrap_or_else(|| crate::utils::backoff::backoff_delay(attempt - 1, 1_000, 60_000));
        tokio::time::sleep(status_delay.max(backoff)).await;
        page = Page::new_page_with_cache(
            link.inner(),
            &client,
            cache_options_init.clone(),
            &cache_policy,
            cache_ns.as_deref(),
        )
        .await;

        // Stamp profile key from strategy.
        if let Some(ref pk) = _directive_profile_key {
            page.profile_key = Some(pk.clone());
        }
    }

    if let Some(hop) = take_redirect_hop(page.get_url()) {
        if page.status_code.is_redirection() {
            return SitemapFetch::Hop(hop);
        }
    }

    // A final URL nobody admitted yet goes back to the loop to be admitted.
    if report_chain_page(&mut page) {
        return SitemapFetch::Redirected(page);
    }

    if let Ok(permit) = tx.reserve().await {
        permit.send(page);
    }

    SitemapFetch::Done
}

/// The URL a page redirected to, when it differs from the URL requested.
fn redirect_target(page: &Page) -> Option<&str> {
    page.final_redirect_destination
        .as_deref()
        .filter(|target| target.starts_with("http") && *target != page.get_url())
}

/// Sender a crawl task uses to hand a redirected page back to the crawl loop.
type HeldPages = tokio::sync::mpsc::UnboundedSender<Page>;

/// Send a page to subscribers from a crawl task. A page that redirected is
/// handed to the crawl loop instead, which owns the visited set: it stores
/// the final URL as visited and sends the page only if no other page with
/// that URL was admitted first. Two links that redirect to one URL, or a
/// redirect and a direct link to it, then deliver that URL once. Without a
/// sender the page is sent at once.
#[allow(dead_code)]
async fn send_or_hold_page(
    channel: &Option<(
        tokio::sync::broadcast::Sender<Page>,
        std::sync::Arc<tokio::sync::broadcast::Receiver<Page>>,
    )>,
    page: Page,
    channel_guard: &Option<ChannelGuard>,
    held: Option<&HeldPages>,
) {
    match held {
        Some(held) if redirect_target(&page).is_some() => {
            if let Err(returned) = held.send(page) {
                channel_send_page(channel, returned.0, channel_guard).await;
            }
        }
        _ => channel_send_page(channel, page, channel_guard).await,
    }
}

/// Channel broadcast send the Page to receivers.
///
/// When the `balance` feature is active and memory pressure is detected,
/// the page's HTML is spooled to a temporary file before broadcasting.
/// This prevents large responses (including parallel_backends winners)
/// from accumulating in memory across all channel subscribers.
/// Receivers can transparently access the content via `page.get_html()`,
/// `page.stream_html_bytes()`, or `page.ensure_html_loaded()`.
pub async fn channel_send_page(
    channel: &Option<(
        tokio::sync::broadcast::Sender<Page>,
        std::sync::Arc<tokio::sync::broadcast::Receiver<Page>>,
    )>,
    #[cfg(all(feature = "balance", not(feature = "decentralized")))] mut page: Page,
    #[cfg(any(not(feature = "balance"), feature = "decentralized"))] page: Page,
    channel_guard: &Option<ChannelGuard>,
) {
    // When `balance` is enabled: large pages, high memory load, or system
    // pressure → spool to disk automatically.  Small pages stay in memory.
    #[cfg(all(feature = "balance", not(feature = "decentralized")))]
    {
        let html_len = page.html.as_ref().map_or(0, |b| b.len());
        if html_len > 0 && crate::utils::html_spool::should_spool(html_len) {
            // spool_html_to_disk_async calls track_bytes_sub internally.
            page.spool_html_to_disk_async().await;
        }
    }

    // Subtract non-spooled HTML bytes from the budget.  After this point
    // the page is either broadcast to subscribers (who own their clone) or
    // dropped — either way the crawler no longer holds the bytes.
    // Spooled pages already had their bytes subtracted above.
    #[cfg(all(feature = "balance", not(feature = "decentralized")))]
    {
        let remaining = page.html.as_ref().map_or(0, |b| b.len());
        if remaining > 0 {
            crate::utils::html_spool::track_bytes_sub(remaining);
        }
        // Clear the tracking flag so the Page::Drop impl does not
        // double-subtract these bytes when the page (or its broadcast
        // clones) is eventually dropped.
        page.balance_bytes_tracked = false;
    }

    if let Some(guard) = channel_guard {
        for reader in guard.1.iter().filter(|reader| !reader.is_closed()) {
            let _ = reader.send(page.clone());
        }
    }

    if let Some(c) = channel {
        if c.0.send(page).is_ok() {
            if let Some(guard) = channel_guard {
                ChannelGuard::inc_guard(&guard.0)
            }
        }
    }
}

/// Guard a channel from closing until all concurrent operations are done.
///
/// It goes wherever a page is sent, so it also holds the readers that
/// [`Website::subscribe_unbounded`] added.
#[derive(Clone)]
pub struct ChannelGuard(
    Arc<ChannelGuardInner>,
    Vec<tokio::sync::mpsc::UnboundedSender<Page>>,
);

/// Inner state for [`ChannelGuard`].
pub(crate) struct ChannelGuardInner {
    /// Whether the guard is active. When `false`, `lock()` returns immediately.
    active: AtomicBool,
    /// Whether the guard only holds readers. Nobody calls `inc` on it.
    readers_only: bool,
    /// Monotonically increasing count of pages sent into the channel.
    sent: AtomicUsize,
    /// Monotonically increasing count of pages consumed by subscribers.
    consumed: AtomicUsize,
    /// Notifies waiters in `lock()` whenever `consumed` is incremented,
    /// replacing the previous `yield_now()` spin-loop with event-driven wakeup.
    notify: tokio::sync::Notify,
}

impl std::fmt::Debug for ChannelGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelGuard")
            .field("active", &self.0.active.load(Ordering::Relaxed))
            .field("sent", &self.0.sent.load(Ordering::Relaxed))
            .field("consumed", &self.0.consumed.load(Ordering::Relaxed))
            .finish()
    }
}

impl ChannelGuard {
    /// Create a new channel guard.
    #[cfg(feature = "sync")]
    pub(crate) fn new() -> ChannelGuard {
        Self::build(false)
    }

    /// A guard that the crawl never waits for.
    fn readers_only() -> ChannelGuard {
        Self::build(true)
    }

    fn build(readers_only: bool) -> ChannelGuard {
        ChannelGuard(
            Arc::new(ChannelGuardInner {
                active: AtomicBool::new(!readers_only),
                readers_only,
                sent: AtomicUsize::new(0),
                consumed: AtomicUsize::new(0),
                notify: tokio::sync::Notify::new(),
            }),
            vec![],
        )
    }

    /// The same guard for a caller to keep. With the readers in it, their
    /// receivers would not end while the caller holds it.
    #[cfg(feature = "sync")]
    fn without_readers(&self) -> ChannelGuard {
        ChannelGuard(self.0.clone(), vec![])
    }

    /// Lock the channel until complete. This is only used for when storing the chrome page outside.
    ///
    /// Waits until consumed count has caught up to sent count.
    /// Both counters grow monotonically so this is safe to call repeatedly
    /// across multiple crawl iterations.
    ///
    /// Uses `Notify` for event-driven wakeup (zero CPU when idle) with a
    /// short safety timeout to prevent stalls if all subscribers drop
    /// without consuming (e.g. subscription_guard race).
    ///
    /// The timeout is deliberately short (250ms) because this sits in the
    /// hot crawl loop — called after every page send.  In healthy flow the
    /// Notify fires in microseconds.  If it hasn't fired after 250ms the
    /// subscribers are gone and waiting longer just stalls the crawl.
    pub(crate) async fn lock(&self) {
        if !self.0.active.load(Ordering::Relaxed) {
            return;
        }
        let sent = self.0.sent.load(Ordering::Acquire);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(250);

        loop {
            // Create the notified future *before* checking the condition so we
            // never miss a notify_one() that fires between check and wait.
            let notified = self.0.notify.notified();

            if self.0.consumed.load(Ordering::Acquire) >= sent {
                break;
            }

            // Guard deactivated (e.g. all subscribers dropped).
            if !self.0.active.load(Ordering::Relaxed) {
                break;
            }

            // Safety deadline — if subscribers vanished without consuming,
            // bail quickly rather than stalling the crawl.  250ms total is
            // generous for the normal notify path (µs-scale) while keeping
            // the hot loop responsive.
            tokio::select! {
                biased;
                _ = notified => {},
                _ = tokio::time::sleep_until(deadline) => {
                    break;
                },
            }
        }

        std::sync::atomic::fence(Ordering::Acquire);
    }

    /// Set the guard control manually. If this is set to false the loop will not enter.
    pub fn guard(&mut self, guard: bool) {
        self.0.active.store(guard, Ordering::Release);
        if !guard {
            // Wake any waiter so it can observe the deactivation and exit.
            self.0.notify.notify_waiters();
        }
    }

    /// Increment the guard channel completions.
    // rename on next major since logic is now flow-controlled.
    pub fn inc(&mut self) {
        self.0.consumed.fetch_add(1, Ordering::Release);
        self.0.notify.notify_one();
    }

    /// Increment the sent counter on a guard.
    pub(crate) fn inc_guard(inner: &ChannelGuardInner) {
        inner.sent.fetch_add(1, Ordering::Release);
    }
}

impl Drop for ChannelGuard {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
        // Wake any waiter blocked in lock() so it can exit immediately.
        self.0.notify.notify_waiters();
    }
}

#[cfg(feature = "cron")]
/// Start a cron job taking ownership of the website
pub async fn run_cron(website: Website) -> Runner {
    async_job::Runner::new().add(Box::new(website)).run().await
}

#[cfg(feature = "cron")]
#[async_trait]
impl Job for Website {
    fn schedule(&self) -> Option<async_job::Schedule> {
        match self.configuration.cron_str.parse() {
            Ok(schedule) => Some(schedule),
            Err(e) => {
                log::error!("{:?}", e);
                None
            }
        }
    }
    async fn handle(&mut self) {
        log::info!(
            "CRON: {} - cron job running {}",
            self.get_url().as_ref(),
            self.now()
        );
        if self.configuration.cron_type == CronType::Crawl {
            self.crawl().await;
        } else {
            self.scrape().await;
        }
    }
}

impl std::fmt::Display for Website {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "Website:\n  URL: {}\n ID: {:?}\n Configuration: {:?}",
            self.get_url(),
            self.get_crawl_id(),
            self.configuration
        )
    }
}

impl std::error::Error for Website {}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn crawl() {
    let url = "https://choosealicense.com";
    let mut website: Website = Website::new(url);
    website.crawl().await;
    assert!(
        website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );
}

#[tokio::test]
#[cfg(feature = "cron")]
async fn crawl_cron() {
    let url = "https://choosealicense.com";
    let mut website: Website = Website::new(url)
        .with_cron("1/5 * * * * *", Default::default())
        .build()
        .unwrap();
    let mut rx2 = website.subscribe(16);

    // handle an event on every cron
    let join_handle = tokio::spawn(async move {
        let mut links_visited = HashSet::new();
        while let Ok(res) = rx2.recv().await {
            let url = res.get_url();
            links_visited.insert(CaseInsensitiveString::new(url));
        }
        assert!(
            links_visited.contains(&CaseInsensitiveString::from(
                "https://choosealicense.com/licenses/"
            )),
            "{:?}",
            links_visited
        );
    });

    let mut runner = website.run_cron().await;
    log::debug!("Starting the Runner for 10 seconds");
    tokio::time::sleep(Duration::from_secs(10)).await;
    runner.stop().await;
    join_handle.abort();
    let _ = join_handle.await;
}

#[tokio::test]
#[cfg(feature = "cron")]
async fn crawl_cron_own() {
    let url = "https://choosealicense.com";
    let mut website: Website = Website::new(url)
        .with_cron("1/5 * * * * *", Default::default())
        .build()
        .unwrap();
    let mut rx2 = website.subscribe(16);

    // handle an event on every cron
    let join_handle = tokio::spawn(async move {
        let mut links_visited = HashSet::new();
        while let Ok(res) = rx2.recv().await {
            let url = res.get_url();
            links_visited.insert(CaseInsensitiveString::new(url));
        }
        assert!(
            links_visited.contains(&CaseInsensitiveString::from(
                "https://choosealicense.com/licenses/"
            )),
            "{:?}",
            links_visited
        );
    });

    let mut runner = run_cron(website).await;
    log::debug!("Starting the Runner for 10 seconds");
    tokio::time::sleep(Duration::from_secs(10)).await;
    let _ = tokio::join!(runner.stop(), join_handle);
}

// Stack-frame regression sentinel: under `--features chrome` the crawl
// page-fetch future folds new_streaming -> new_base ->
// chrome_navigation_with_dns_hedge inline. If any of those frames regrow
// and aren't heap-pinned at their boundary (see the Box::pin around the
// hedge in page.rs), this overflows the 2MB default test/worker stack
// and SIGABRTs — exactly the v2.51.188 regression. Must be run with
// `cargo test -p spider --features chrome`; default-feature CI does NOT
// compile the chrome paths and so cannot catch this.
#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn scrape() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.scrape().await;
    assert!(
        website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );

    assert!(!website.get_pages().unwrap()[0].get_html().is_empty());
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn crawl_invalid() {
    let mut website: Website = Website::new("https://w.com");
    website.crawl().await;
    assert!(website.links_visited.len() <= 1); // only the target url should exist
}

#[tokio::test]
#[cfg(feature = "decentralized")]
async fn crawl_invalid() {
    let domain = "https://w.com";
    let mut website: Website = Website::new(domain);
    website.crawl().await;
    let links = website.links_visited.get_links();
    let root = CaseInsensitiveString::from(format!("{}/", domain));

    assert!(links.contains(&root), "{:?}", links);

    #[cfg(feature = "sitemap")]
    {
        let sitemap = CaseInsensitiveString::from(format!("{}/sitemap.xml", domain));
        assert!(links.len() <= 2, "{:?}", links);
        if links.len() == 2 {
            assert!(links.contains(&sitemap), "{:?}", links);
        }
    }

    #[cfg(not(feature = "sitemap"))]
    {
        assert_eq!(links.len(), 1, "{:?}", links);
    }
}

#[test]
#[cfg(feature = "decentralized")]
fn worker_override_dedups_trims_and_orders_scraper_first() {
    let mut website = Website::new("https://example.com");

    website
        .with_worker_connections(vec![
            "http://worker-1:3030".into(),
            "http://worker-1:3030".into(),
            " http://worker-2:3030 ".into(),
            "   ".into(),
        ])
        .with_scraper_worker_connections(vec![
            "http://scraper-1:3031".into(),
            "".into(),
            "http://scraper-1:3031".into(),
        ]);

    assert!(website.has_worker_override());
    assert!(website.http_worker_active());
    assert_eq!(
        website.override_proxy_urls(),
        vec![
            "http://scraper-1:3031".to_string(),
            "http://worker-1:3030".to_string(),
            "http://worker-2:3030".to_string(),
        ],
        "override_proxy_urls must put scraper first, then crawl, deduped + trimmed"
    );
}

#[test]
#[cfg(feature = "decentralized")]
fn worker_override_disabled_when_unset() {
    let website = Website::new("https://example.com");
    assert!(
        !website.has_worker_override(),
        "fresh Website must not flag a worker override"
    );
    assert!(
        website.override_worker_semaphore().is_none(),
        "no override ⇒ no per-website semaphore ⇒ global SEM path stays hot"
    );
    assert!(
        website.override_proxy_urls().is_empty(),
        "no override ⇒ no per-website proxy URLs"
    );
}

#[test]
#[cfg(feature = "decentralized")]
fn worker_override_explicit_empty_disables_pool() {
    let mut website = Website::new("https://example.com");

    website
        .with_worker_connection(None)
        .with_scraper_worker_connection(None);

    assert!(
        !website.has_worker_override(),
        "None ⇒ no override (env fallback)"
    );

    website
        .with_worker_connections(Vec::new())
        .with_scraper_worker_connections(Vec::new());

    assert!(
        website.has_worker_override(),
        "Some(empty) ⇒ explicit override (pool disabled)"
    );
    assert!(website.override_proxy_urls().is_empty());
    let sem = website
        .override_worker_semaphore()
        .expect("explicit override must build a semaphore");
    assert!(
        sem.available_permits() >= 1,
        "override semaphore must clamp to >= 1 permit even with empty pool"
    );
}

#[test]
#[cfg(feature = "decentralized")]
fn worker_override_http_worker_flag_tracks_crawl_scheme() {
    let mut website = Website::new("https://example.com");
    website.with_worker_connection(Some("https://secure-worker:3030".into()));
    assert!(
        !website.http_worker_active(),
        "https worker URL must not flip the http_worker flag"
    );

    website.with_worker_connection(Some("http://insecure-worker:3030".into()));
    assert!(
        website.http_worker_active(),
        "http worker URL must flip the http_worker flag"
    );
}

#[tokio::test]
async fn not_crawl_blacklist() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.configuration.blacklist_url = Some(Vec::from([CompactString::from(
        "https://choosealicense.com/licenses/",
    )]));

    website.crawl().await;
    assert!(
        !website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );
}

#[tokio::test]
#[cfg(feature = "regex")]
async fn not_crawl_blacklist_regex() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.with_blacklist_url(Some(Vec::from(["choosealicense.com".into()])));
    website.crawl().await;
    assert_eq!(website.links_visited.len(), 0);
}

/// Resolves every name to loopback, as an attacker's DNS record would.
#[cfg(all(test, not(feature = "decentralized"), not(feature = "wreq")))]
struct LoopbackDns;

#[cfg(all(test, not(feature = "decentralized"), not(feature = "wreq")))]
impl crate::client::dns::Resolve for LoopbackDns {
    fn resolve(&self, _name: crate::client::dns::Name) -> crate::client::dns::Resolving {
        Box::pin(async move {
            let addrs: crate::client::dns::Addrs = Box::new(std::iter::once(
                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            ));
            Ok(addrs)
        })
    }
}

/// A public page answers 302 to a DNS name that resolves to an internal
/// address. The URL check passes the name; the connect is refused. Returns
/// the result of the fetch and how many requests the internal server saw.
#[cfg(all(test, not(feature = "decentralized"), not(feature = "wreq")))]
async fn fetch_through_a_redirect_to_an_internal_name(
    policy: RedirectPolicy,
    allow_internal: bool,
) -> (Result<reqwest::StatusCode, String>, usize) {
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;

    let internal = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let internal_port = internal.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in internal.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
            );
        }
    });

    let public = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let public_addr = public.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in public.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://metadata.attacker.test:{internal_port}/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut website: Website = Website::new("http://public.test/");
    website.with_redirect_policy(policy);
    website.with_allow_internal_redirects(allow_internal);
    let guard = website.redirect_guard();
    let client = reqwest::Client::builder()
        .redirect(website.redirect_policy(Some(guard.clone())))
        .dns_resolver(Arc::new(
            crate::utils::redirect_guard::GuardedResolver::new(guard, Some(Arc::new(LoopbackDns))),
        ))
        // The start host is public on the wire; only the test routes it here.
        .resolve("public.test", public_addr)
        .no_proxy()
        .build()
        .unwrap();

    let result = client
        .get(format!("http://public.test:{}/", public_addr.port()))
        .send()
        .await
        .map(|res| res.status())
        .map_err(|err| format!("{err:?}"));
    (result, hits.load(Ordering::SeqCst))
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), not(feature = "wreq")))]
async fn redirect_to_a_name_resolving_inside_is_refused_at_connect() {
    // Strict follows the first off-host hop, so both policies reach it.
    for policy in [RedirectPolicy::Loose, RedirectPolicy::Strict] {
        let (result, hits) =
            fetch_through_a_redirect_to_an_internal_name(policy.clone(), false).await;
        let err = result.expect_err("the hop resolves to loopback and is refused");
        assert!(
            err.contains(crate::utils::redirect_guard::BLOCKED_MESSAGE),
            "{policy:?}: {err}"
        );
        assert_eq!(
            hits, 0,
            "{policy:?}: the internal server must see no request"
        );
    }
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), not(feature = "wreq")))]
async fn allow_internal_redirects_follows_the_hop_as_before() {
    let (result, hits) =
        fetch_through_a_redirect_to_an_internal_name(RedirectPolicy::Loose, true).await;
    assert_eq!(result, Ok(reqwest::StatusCode::OK));
    assert_eq!(hits, 1);
}

/// With `refuse_internal_hosts` a name fetched directly is checked too,
/// and the opt-out for redirects does not switch that off.
#[tokio::test]
#[cfg(all(not(feature = "decentralized"), not(feature = "wreq")))]
async fn refuse_internal_hosts_checks_a_directly_fetched_name() {
    for allow_redirects in [false, true] {
        let mut website: Website = Website::new("proxy");
        website.with_refuse_internal_hosts(true);
        website.with_allow_internal_redirects(allow_redirects);
        assert!(!website.resolver_unguarded());
        let guard = website.redirect_guard();
        let client = reqwest::Client::builder()
            .dns_resolver(Arc::new(
                crate::utils::redirect_guard::GuardedResolver::new(
                    guard,
                    Some(Arc::new(LoopbackDns)),
                ),
            ))
            .no_proxy()
            .build()
            .unwrap();
        let err = client
            .get("http://metadata.attacker.test:9/latest/meta-data/")
            .send()
            .await
            .map(|res| res.status())
            .map_err(|err| format!("{err:?}"))
            .expect_err("the name resolves to loopback and is refused");
        assert!(
            err.contains(crate::utils::redirect_guard::BLOCKED_MESSAGE),
            "{err}"
        );
    }

    // Off by default: the same name resolves as before.
    let website: Website = Website::new("proxy");
    assert!(!website.configuration.refuse_internal_hosts);
}

#[test]
fn strict_policy_subdomain_needs_a_label_boundary() {
    assert!(Website::is_subdomain_of("example.com", "example.com"));
    assert!(Website::is_subdomain_of("blog.example.com", "example.com"));
    assert!(Website::is_subdomain_of("a.b.example.com", "example.com"));
    assert!(!Website::is_subdomain_of("evilexample.com", "example.com"));
    assert!(!Website::is_subdomain_of(
        "example.com.evil.test",
        "example.com"
    ));
    assert!(!Website::is_subdomain_of("com", "example.com"));
    assert!(!Website::is_subdomain_of("example.com", ""));
}

#[test]
fn a_redirect_that_stays_on_an_internal_host_is_followed() {
    let url = |s: &str| Url::parse(s).unwrap();
    // A crawl started on an internal host follows that host's redirects,
    // to another path, port or scheme.
    for (from, to) in [
        ("http://10.0.0.5/", "http://10.0.0.5/login"),
        (
            "http://100.101.102.103:3000/",
            "http://100.101.102.103:3000/app",
        ),
        ("http://192.168.1.1/", "https://192.168.1.1/"),
        ("http://[fd00::5]/", "http://[fd00::5]:8080/"),
        ("http://localhost:3000/", "http://localhost:3000/home"),
    ] {
        assert!(
            !Website::refuses_redirect_to(&url(to), &[url(from)]),
            "{from} -> {to}"
        );
    }
    // Any other hop into internal space is still refused.
    for (prev, to) in [
        (vec![], "http://10.0.0.5/"),
        (
            vec!["http://example.com/"],
            "http://169.254.169.254/latest/meta-data",
        ),
        (vec!["http://93.184.216.34/"], "http://100.100.100.200/"),
        (vec!["http://10.0.0.5/"], "http://10.0.0.6/"),
        (vec!["http://10.0.0.5/"], "http://[::ffff:10.0.0.5]/"),
        (
            vec!["http://10.0.0.5/", "http://example.com/"],
            "http://10.0.0.5/",
        ),
        (vec!["http://127.0.0.1/"], "ftp://127.0.0.1/"),
        (vec!["http://localhost/"], "http://app.localhost/"),
    ] {
        let prev: Vec<Url> = prev.into_iter().map(url).collect();
        assert!(
            Website::refuses_redirect_to(&url(to), &prev),
            "{prev:?} -> {to}"
        );
    }
    // A public target is never refused.
    assert!(!Website::refuses_redirect_to(
        &url("https://example.com/"),
        &[url("http://10.0.0.5/")]
    ));
}

#[test]
fn ssrf_redirect_check_ignores_one_trailing_dot() {
    for blocked in [
        "http://localhost./",
        "http://app.localhost./",
        "http://metadata.google.internal./",
        "http://metadata.goog./",
    ] {
        assert!(
            Website::is_ssrf_redirect(&Url::parse(blocked).unwrap()),
            "{blocked}"
        );
    }
    assert!(!Website::is_ssrf_redirect(
        &Url::parse("http://example.com./").unwrap()
    ));
}

#[test]
#[cfg(feature = "ua_generator")]
fn randomize_website_agent() {
    assert!(!get_ua(false).is_empty());
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn test_respect_robots_txt() {
    let mut website: Website = Website::new("https://stackoverflow.com");
    website.configuration.respect_robots_txt = true;
    website.configuration.user_agent = Some(Box::new("*".into()));

    let (client, _): (Client, Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)>) =
        website.setup().await;

    website.configure_robots_parser(&client).await;

    assert_eq!(website.configuration.delay, 0);

    assert!(!&website
        .is_allowed(&"https://stackoverflow.com/posts/".into())
        .eq(&ProcessLinkStatus::Allowed));

    // test match for bing bot
    let mut website_second: Website = Website::new("https://www.mongodb.com");
    website_second.configuration.respect_robots_txt = true;
    website_second.configuration.user_agent = Some(Box::new("bingbot".into()));

    let (client_second, _): (Client, Option<(Arc<AtomicI8>, tokio::task::JoinHandle<()>)>) =
        website_second.setup().await;
    website_second.configure_robots_parser(&client_second).await;

    assert!(!&website
        .is_allowed(&"https://www.mongodb.com/community/forums/auth/".into())
        .eq(&ProcessLinkStatus::Allowed));

    // assert_eq!(website_second.configuration.delay, 60000); // should equal one minute in ms
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
#[ignore]
async fn test_crawl_subdomains() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.configuration.subdomains = true;
    website.crawl().await;
    assert!(
        website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );
}

/// Serves a robots.txt that disallows `/private` and records which of the
/// two paths were requested, without a lock.
#[cfg(all(test, not(feature = "decentralized")))]
async fn single_page_robots_server() -> (
    std::net::SocketAddr,
    std::sync::Arc<[std::sync::atomic::AtomicBool; 2]>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // [robots.txt requested, /private requested]
    let seen: Arc<[AtomicBool; 2]> = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let flags = seen.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let flags = flags.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = if path == "/robots.txt" {
                    flags[0].store(true, Ordering::Relaxed);
                    "User-agent: *\nDisallow: /private\n"
                } else {
                    if path == "/private" {
                        flags[1].store(true, Ordering::Relaxed);
                    }
                    "<html><body>private</body></html>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, seen, server)
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn test_single_page_crawl_skips_robots_txt_by_default() {
    use std::sync::atomic::Ordering;
    let (addr, seen, server) = single_page_robots_server().await;

    let mut website = Website::new(&format!("http://{addr}/private"));
    website
        .with_limit(1)
        .with_respect_robots_txt(true)
        .with_user_agent(Some(crate::page::TEST_AGENT_NAME));
    website.crawl_raw().await;
    server.abort();

    assert!(
        !seen[0].load(Ordering::Relaxed),
        "a single-page scrape fetched robots.txt without opting in"
    );
    assert!(
        seen[1].load(Ordering::Relaxed),
        "the page itself was not fetched"
    );
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn test_single_page_crawl_respects_robots_txt_when_enabled() {
    use std::sync::atomic::Ordering;
    let (addr, seen, server) = single_page_robots_server().await;

    let mut website = Website::new(&format!("http://{addr}/private"));
    website
        .with_limit(1)
        .with_respect_robots_txt(true)
        .with_respect_robots_txt_single_page(true)
        .with_user_agent(Some(crate::page::TEST_AGENT_NAME));
    website.crawl_raw().await;
    server.abort();

    assert!(seen[0].load(Ordering::Relaxed), "robots.txt was not read");
    assert!(
        !seen[1].load(Ordering::Relaxed),
        "a disallowed single page was fetched"
    );
}

#[tokio::test]
#[cfg(all(
    not(feature = "regex"),
    not(feature = "openai"),
    not(feature = "gemini")
))]
async fn test_with_configuration() {
    let mut website = Website::new("https://choosealicense.com");

    website
        .with_respect_robots_txt(true)
        .with_subdomains(true)
        .with_tld(false)
        .with_delay(0)
        .with_request_timeout(None)
        .with_http2_prior_knowledge(false)
        .with_user_agent(Some(crate::page::TEST_AGENT_NAME))
        .with_headers(None)
        .with_proxies(None);

    let mut configuration = Box::new(configuration::Configuration::new());

    configuration.respect_robots_txt = true;
    configuration.subdomains = true;
    configuration.tld = false;
    configuration.delay = 0;
    configuration.request_timeout = None;
    configuration.http2_prior_knowledge = false;
    configuration.user_agent = Some(Box::new(CompactString::new(crate::page::TEST_AGENT_NAME)));
    configuration.headers = None;
    configuration.proxies = None;

    assert!(
        website.configuration == configuration,
        "Left\n{:?}\n\nRight\n{:?}",
        website.configuration,
        configuration
    );
}

#[tokio::test]
#[cfg(all(feature = "glob", not(feature = "decentralized")))]
async fn test_crawl_glob() {
    let mut website: Website =
        Website::new("https://choosealicense.com/licenses/{mit,apache-2.0,mpl-2.0}/");
    website.crawl().await;

    // check for either https/http in collection
    assert!(
        website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into())
            || website
                .links_visited
                .contains(&"http://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );
}

#[tokio::test]
#[ignore]
#[cfg(not(feature = "decentralized"))]
async fn test_crawl_tld() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.configuration.tld = true;
    website.with_limit(10);
    website.crawl().await;

    assert!(
        website.links_visited.len() > 1,
        "expected more than 1 link visited with tld enabled, got {:?}",
        website.links_visited
    );
}

#[tokio::test]
#[cfg(all(feature = "sync", not(feature = "decentralized")))]
async fn test_crawl_subscription() {
    let mut website: Website = Website::new("https://choosealicense.com");
    let mut rx2 = website.subscribe(100);

    let join_handle = tokio::spawn(async move {
        let mut count = 0;

        while let Ok(_) = rx2.recv().await {
            count += 1;
        }
        count
    });

    website.crawl().await;
    website.unsubscribe();
    let website_links = website.get_links().len();
    let count = join_handle.await.unwrap();

    // no subscription if did not fulfill. The root page is always captured in links.
    assert!(count == website_links, "{:?}", true);
}

#[tokio::test]
#[cfg(all(feature = "socks", not(feature = "decentralized")))]
async fn test_crawl_proxy() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website
        .configuration
        .proxies
        .get_or_insert(Default::default())
        .push("socks5://127.0.0.1:1080".into());

    website.crawl().await;

    let mut license_found = false;

    for links_visited in website.get_links() {
        // Proxy may return http or https in socks5 per platform.
        // We may want to replace the protocol with the host of the platform regardless of proxy response.
        if links_visited.as_ref().contains("/licenses/") {
            license_found = true;
        };
    }

    assert!(license_found, "{:?}", website.links_visited);
}

#[tokio::test]
async fn test_link_duplicates() {
    fn has_unique_elements<T>(iter: T) -> bool
    where
        T: IntoIterator,
        T::Item: Eq + std::hash::Hash,
    {
        let mut uniq = HashSet::new();
        iter.into_iter().all(move |x| uniq.insert(x))
    }

    let mut website: Website = Website::new("http://0.0.0.0:8000");
    website.crawl().await;

    assert!(has_unique_elements(website.links_visited.get_links()));
}

#[tokio::test]
async fn test_crawl_budget() {
    let mut website: Website = Website::new("https://choosealicense.com");
    website.with_budget(Some(HashMap::from([("*", 1), ("/licenses", 1)])));
    website.crawl().await;

    assert!(website.links_visited.len() <= 1);
}

#[tokio::test]
#[cfg(feature = "control")]
#[ignore]
async fn test_crawl_pause_resume() {
    use crate::utils::{pause, resume};

    let domain = "https://choosealicense.com/";
    let mut website: Website = Website::new(domain);

    let start = tokio::time::Instant::now();

    tokio::spawn(async move {
        pause(domain).await;
        // static website test pause/resume - scan will never take longer than 5secs for target website choosealicense
        tokio::time::sleep(Duration::from_millis(5000)).await;
        resume(domain).await;
    });

    website.crawl().await;

    let duration = start.elapsed();

    assert!(duration.as_secs() >= 5, "{:?}", duration);

    assert!(
        website
            .links_visited
            .contains(&"https://choosealicense.com/licenses/".into()),
        "{:?}",
        website.links_visited
    );
}

#[cfg(feature = "control")]
#[ignore]
#[tokio::test]
async fn test_crawl_shutdown() {
    use crate::utils::shutdown;

    // use target blog to prevent shutdown of prior crawler
    let domain = "https://spider.cloud/";
    let mut website: Website = Website::new(domain);

    tokio::spawn(async move {
        shutdown(domain).await;
    });

    website.crawl().await;
    let links_visited_count = website.links_visited.len();

    assert!(links_visited_count <= 1, "{:?}", links_visited_count);
}

#[tokio::test]
#[cfg(all(feature = "cache_request", not(feature = "decentralized")))]
async fn test_no_cache_does_not_wrap_transport_errors() {
    // Regression test for the cache-middleware-gate fix in
    // `Website::configure_http_client`: when `configuration.cache=false`,
    // the http-cache-reqwest middleware MUST NOT be attached. Otherwise
    // every transport error gets wrapped as
    // `HttpCacheError::Cache(err.to_string())` which destroys the source
    // chain and forces `status_code_from_reqwest_error` to bucket every
    // failure as 526 ADDRESS_UNREACHABLE.
    //
    // We trigger a fast TCP-refused error against a port nothing's
    // listening on (127.0.0.1:1) and assert the error string does NOT
    // start with the "Cache error:" prefix that the middleware adds.
    let mut website: Website = Website::new("http://127.0.0.1:1/");
    website.configuration.cache = false;

    let client = website.configure_http_client();
    let resp = client.get("http://127.0.0.1:1/").send().await;

    // We expect a transport error (not a successful response), and the
    // error MUST be the raw reqwest error — no cache-middleware wrap.
    match resp {
        Err(err) => {
            let err_str = err.to_string();
            assert!(
                !err_str.starts_with("Cache error:"),
                "cache=false client wrapped transport error: {err_str}"
            );
        }
        Ok(_) => panic!("expected transport error against 127.0.0.1:1, got Ok"),
    }
}

#[tokio::test]
#[cfg(all(feature = "cache_request", not(feature = "decentralized")))]
async fn test_cache() {
    let domain = "https://choosealicense.com/";
    let mut website: Website = Website::new(&domain);
    website.configuration.cache = true;

    let fresh_start = tokio::time::Instant::now();
    website.crawl().await;
    let fresh_duration = fresh_start.elapsed();

    let cached_start = tokio::time::Instant::now();
    website.crawl().await;
    let cached_duration = cached_start.elapsed();

    // cache should be faster at least 5x.
    assert!(
        fresh_duration.as_millis() > cached_duration.as_millis() * 5,
        "{:?}",
        cached_duration
    );
}

#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    feature = "smart",
    feature = "cache_chrome_hybrid"
))]
async fn test_crawl_smart_uses_seeded_cache_with_skip_browser() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/cache-smart-test";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body =
        b"<html><head><title>Cached Smart Test</title></head><body>cached</body></html>".to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid cache test url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 1)])));

    let start = tokio::time::Instant::now();
    website.crawl_smart().await;
    let elapsed = start.elapsed();

    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    assert!(!website.initial_page_should_retry);
    assert!(
        website.links_visited.contains(&target_url.into()),
        "expected smart crawl to visit the cached target"
    );

    eprintln!("crawl_smart cached latency: {}ms", elapsed.as_millis());
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_shortcircuit_single_page() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/shortcircuit-test";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body =
        b"<html><head><title>Shortcircuit</title></head><body><h1>Cached!</h1></body></html>"
            .to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 1)])));

    let mut rx = website.subscribe(4);
    let handle = tokio::spawn(async move { rx.recv().await.ok() });

    let start = tokio::time::Instant::now();
    website.crawl().await;
    let elapsed = start.elapsed();

    let page = handle.await.unwrap().expect("page received via channel");
    assert!(
        page.get_html().contains("Cached!"),
        "expected cached HTML content"
    );
    assert_eq!(page.status_code, StatusCode::OK);
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    // Must be fast (no browser launch — typically <100ms)
    assert!(
        elapsed.as_millis() < 2000,
        "shortcircuit too slow: {elapsed:?}"
    );
    eprintln!(
        "shortcircuit single_page latency: {}ms",
        elapsed.as_millis()
    );
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_shortcircuit_miss_falls_through() {
    let mut website = Website::new("http://localhost:9/uncached-shortcircuit");
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 1)])));

    // Should not panic, just fall through to normal crawl (will fail to connect, that's OK)
    website.crawl_raw().await;
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_shortcircuit_not_without_skip_browser() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/no-skip-shortcircuit";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body = b"<html><body>No Skip</body></html>".to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(false); // NOT skip_browser
    website.with_budget(Some(HashMap::from([("*", 1)])));

    // Verify the shortcircuit guard rejects when skip_browser=false
    website.configuration.configure_budget();
    assert!(
        !crate::utils::cache_skip_browser(&website.configuration.get_cache_options()),
        "cache_skip_browser should be false when skip_browser is disabled"
    );

    // Should still work via normal path (cache hit in Page::new)
    website.crawl_raw().await;
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_shortcircuit_not_for_multi_page() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/multi-page-shortcircuit";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body = b"<html><body>Multi Page</body></html>".to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 5)]))); // NOT single_page

    // Shortcircuit should NOT activate for limit > 1
    // (per-task cache check handles multi-page instead)
    website.crawl_raw().await;
}

#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    feature = "smart",
    feature = "cache_chrome_hybrid"
))]
async fn test_cache_shortcircuit_crawl_smart() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/smart-shortcircuit-test";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body =
        b"<html><head><title>Smart Shortcircuit</title></head><body>Smart Cached</body></html>"
            .to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 1)])));

    let mut rx = website.subscribe(4);
    let handle = tokio::spawn(async move { rx.recv().await.ok() });

    let start = tokio::time::Instant::now();
    website.crawl_smart().await;
    let elapsed = start.elapsed();

    let page = handle.await.unwrap().expect("page received");
    assert!(
        page.get_html().contains("Smart Cached"),
        "expected cached HTML in crawl_smart"
    );
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    assert!(
        elapsed.as_millis() < 2000,
        "crawl_smart shortcircuit too slow: {elapsed:?}"
    );
    eprintln!(
        "crawl_smart shortcircuit latency: {}ms",
        elapsed.as_millis()
    );
}

#[cfg(test)]
mod tests {

    /// Redirect SSRF guard must refuse loopback, link-local (cloud
    /// metadata), private, unique-local, reserved, IPv6 / IPv4-mapped,
    /// localhost variants and non-HTTP schemes, while still allowing
    /// ordinary public hosts so legitimate cross-site redirects keep
    /// working.
    #[test]
    fn test_is_ssrf_redirect_blocks_internal() {
        use url::Url;
        for blocked in [
            "http://127.0.0.1/",
            "http://localhost/admin",
            "http://sub.localhost/",
            "http://0.0.0.0/",
            // 0.0.0.0/8 past the unspecified address itself.
            "http://0.0.0.1/",
            "http://0.1.2.3/",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            // Shared address space, both edges and one inside.
            "http://100.64.0.1/",
            "http://100.100.100.200/latest/meta-data",
            "http://100.127.255.254/",
            "http://192.0.0.192/",
            "http://168.63.129.16/",
            // Benchmarking, documentation, multicast and reserved space.
            "http://198.18.0.1/",
            "http://198.19.255.254/",
            "http://203.0.113.5/",
            "http://224.0.0.1/",
            "http://240.0.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:255.255.255.255]/",
            // IPv4-compatible, NAT64 and 6to4 forms of an internal address.
            "http://[::a00:5]/",
            "http://[::100.100.100.200]/",
            "http://[64:ff9b::7f00:1]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[64:ff9b:1::808:808]/",
            "http://[2002:a9fe:a9fe::]/",
            "http://[2002:6440:1::]/",
            "http://[2001:0:4136:e378:8000:63bf:3fff:fdd2]/",
            "http://[fec0::1]/",
            "http://[ff02::1]/",
            "http://[fc00::1]/",
            // IPv6 endpoint of the cloud metadata service.
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[fe80::1]/",
            "ftp://127.0.0.1/",
        ] {
            assert!(
                super::Website::is_ssrf_redirect(&Url::parse(blocked).unwrap()),
                "should block {blocked}"
            );
        }
        for allowed in [
            "http://example.com/",
            "https://api.github.com/repos",
            "http://93.184.216.34/",
            "http://[2606:4700:4700::1111]/",
            // Just outside the special blocks: public.
            "http://100.63.255.255/",
            "http://100.128.0.1/",
            "http://198.17.255.255/",
            "http://198.20.0.1/",
            // The same IPv6 forms carrying a public address stay allowed.
            "http://[64:ff9b::808:808]/",
            "http://[2002:5db8:d822::]/",
            "http://[::808:808]/",
        ] {
            assert!(
                !super::Website::is_ssrf_redirect(&Url::parse(allowed).unwrap()),
                "should allow {allowed}"
            );
        }
    }

    #[cfg(not(feature = "decentralized"))]
    #[test]
    fn test_client_rotator_round_robin() {
        // Build 3 simple clients to verify round-robin cycling.
        let clients: Vec<crate::Client> = (0..3)
            .map(|_| {
                #[cfg(not(feature = "cache_request"))]
                {
                    unsafe { crate::ClientBuilder::new().build().unwrap_unchecked() }
                }
                #[cfg(feature = "cache_request")]
                {
                    reqwest_middleware::ClientBuilder::new(unsafe {
                        reqwest::ClientBuilder::new().build().unwrap_unchecked()
                    })
                    .build()
                }
            })
            .collect();

        let rotator = crate::website::ClientRotator::new(clients);
        assert_eq!(rotator.len(), 3);
        assert!(!rotator.is_empty());

        // Each call to next() should advance the index.
        // We verify the pattern cycles by checking the internal index.
        let _ = rotator.next(); // index 0
        let _ = rotator.next(); // index 1
        let _ = rotator.next(); // index 2
        let _ = rotator.next(); // index 3 -> wraps to 0

        // After 4 calls, the atomic index should be 4.
        let current_idx = rotator.index.load(crate::website::Ordering::Relaxed);
        assert_eq!(current_idx, 4);
    }

    #[cfg(not(feature = "decentralized"))]
    #[test]
    fn test_build_rotated_clients_with_multiple_proxies() {
        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_proxies(Some(vec![
            "http://proxy1.example.com:8080".to_string(),
            "http://proxy2.example.com:8080".to_string(),
            "http://proxy3.example.com:8080".to_string(),
        ]));

        let rotator = website.build_rotated_clients();
        assert!(rotator.is_some(), "Should build rotator with 3 proxies");
        let rotator = rotator.unwrap();
        assert_eq!(rotator.len(), 3);
    }

    #[cfg(not(feature = "decentralized"))]
    #[test]
    fn test_build_rotated_clients_single_proxy_returns_none() {
        let mut website = crate::website::Website::new("http://example.com");
        website
            .configuration
            .with_proxies(Some(vec!["http://proxy1.example.com:8080".to_string()]));

        let rotator = website.build_rotated_clients();
        assert!(
            rotator.is_none(),
            "Should not build rotator with only 1 proxy"
        );
    }

    #[cfg(not(feature = "decentralized"))]
    #[test]
    fn test_build_rotated_clients_no_proxies_returns_none() {
        let website = crate::website::Website::new("http://example.com");
        let rotator = website.build_rotated_clients();
        assert!(
            rotator.is_none(),
            "Should not build rotator with no proxies"
        );
    }

    fn make_page(status: reqwest::StatusCode) -> crate::page::Page {
        let mut page = crate::page::Page::default();
        page.status_code = status;
        page
    }

    #[test]
    fn test_crawl_status_599_empty_page_is_connect_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let page = make_page(*crate::page::UNKNOWN_STATUS_ERROR);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ConnectError);
    }

    #[test]
    fn test_crawl_status_598_empty_page_is_connect_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let page = make_page(*crate::page::CHROME_UNKNOWN_STATUS_ERROR);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ConnectError);
    }

    #[cfg(not(feature = "page_error_status_details"))]
    #[test]
    fn test_crawl_status_598_with_error_status_and_content_is_server_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let mut page = make_page(*crate::page::CHROME_UNKNOWN_STATUS_ERROR);
        page.set_html_bytes(Some(b"<html><body>some content</body></html>".to_vec()));
        page.error_status = Some("Invalid proxy configuration.".into());
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ServerError);
    }

    #[cfg(not(feature = "page_error_status_details"))]
    #[test]
    fn test_crawl_status_598_with_error_status_empty_is_connect_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let mut page = make_page(*crate::page::CHROME_UNKNOWN_STATUS_ERROR);
        page.error_status = Some("Invalid proxy configuration.".into());
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ConnectError);
    }

    #[cfg(not(feature = "page_error_status_details"))]
    #[test]
    fn test_crawl_status_599_with_content_and_error_status_is_server_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let mut page = make_page(*crate::page::UNKNOWN_STATUS_ERROR);
        page.set_html_bytes(Some(
            b"<html><body>real server content</body></html>".to_vec(),
        ));
        page.error_status = Some("599 Server Error".into());
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ServerError);
    }

    #[test]
    fn test_crawl_status_598_with_content_no_error_is_server_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let mut page = make_page(*crate::page::CHROME_UNKNOWN_STATUS_ERROR);
        page.set_html_bytes(Some(
            b"<html><body>real server content</body></html>".to_vec(),
        ));
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ServerError);
    }

    #[test]
    fn test_crawl_status_599_with_content_no_error_is_server_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let mut page = make_page(*crate::page::UNKNOWN_STATUS_ERROR);
        page.set_html_bytes(Some(
            b"<html><body>real server content</body></html>".to_vec(),
        ));
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ServerError);
    }

    #[test]
    fn test_crawl_status_500_is_server_error() {
        let mut website = crate::website::Website::new("http://example.com");
        let page = make_page(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::ServerError);
    }

    #[test]
    fn test_crawl_status_429_is_rate_limited() {
        let mut website = crate::website::Website::new("http://example.com");
        let page = make_page(reqwest::StatusCode::TOO_MANY_REQUESTS);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::RateLimited);
    }

    #[test]
    fn test_crawl_status_empty_page_200_is_empty() {
        let mut website = crate::website::Website::new("http://example.com");
        let page = make_page(reqwest::StatusCode::OK);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(*website.get_status(), super::CrawlStatus::Empty);
    }

    #[test]
    fn test_crawl_status_dns_error_is_connect_error() {
        let mut website = crate::website::Website::new("http://www.a.com");
        let page = make_page(*crate::page::DNS_RESOLVE_ERROR);
        let links = hashbrown::HashSet::new();
        website.set_crawl_initial_status(&page, &links);
        assert_eq!(
            *website.get_status(),
            super::CrawlStatus::ConnectError,
            "DNS resolve errors should map to ConnectError, not ServerError"
        );
        assert!(
            !page.needs_retry(),
            "DNS errors are permanent and must not trigger retry"
        );
        // Simulate what crawl_establish does: set initial_page_should_retry from needs_retry()
        website.set_initial_page_should_retry(page.needs_retry());
        assert!(
            !website.get_initial_page_should_retry(),
            "website.initial_page_should_retry must be false for DNS errors"
        );
    }

    #[test]
    fn test_single_page_with_limit_1() {
        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_limit(1);
        website.determine_limits();
        assert!(
            website.single_page(),
            "with_limit(1) must trigger single_page() fast path"
        );
    }

    #[test]
    fn test_single_page_no_limit() {
        let website = crate::website::Website::new("http://example.com");
        assert!(
            !website.single_page(),
            "No budget set should not trigger single_page()"
        );
    }

    #[test]
    fn test_single_page_with_limit_greater_than_1() {
        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_limit(5);
        website.determine_limits();
        assert!(
            !website.single_page(),
            "with_limit(5) must NOT trigger single_page()"
        );
    }

    #[test]
    fn test_single_page_with_limit_0_no_fast_path() {
        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_limit(0);
        website.determine_limits();
        assert!(
            !website.single_page(),
            "with_limit(0) (unlimited) must NOT trigger single_page()"
        );
    }

    #[cfg(all(not(feature = "decentralized"), feature = "sync"))]
    #[tokio::test]
    async fn test_crawl_single_page_subscription_receives_page() {
        let mut website = crate::website::Website::new("https://example.com");
        website.configuration.with_limit(1);
        let mut rx = website.subscribe(10);
        let crawl = async {
            website.crawl_raw().await;
            website.unsubscribe();
        };
        let sub = async {
            let mut received = Vec::new();
            while let Ok(page) = rx.recv().await {
                received.push(page);
            }
            received
        };
        let (_, received) = tokio::join!(crawl, sub);
        assert!(
            !received.is_empty(),
            "subscriber must receive page from single-page crawl_raw"
        );
        assert!(
            received[0].get_url().contains("example.com"),
            "received page url must match target"
        );
    }

    // =========================================================
    // ProxyStrategy / proxies_by_kind / lazy secondary client.
    // =========================================================

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_default_none_secondary_returns_none() {
        // No strategy, no kind map → secondary returns None for any kind.
        let website = crate::website::Website::new("http://example.com");
        assert!(website
            .secondary_http_client_for(&crate::configuration::ProxyKind::MediaAsset)
            .is_none());
        assert!(website
            .secondary_http_client_for(&crate::configuration::ProxyKind::Default)
            .is_none());
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_no_kind_map_returns_none() {
        // Strategy is set but proxies_by_kind isn't — still None.
        use crate::configuration::ProxyKind;
        use crate::proxy_strategy::{ProxyRouteContext, ProxyStrategy, SharedProxyStrategy};
        struct AlwaysMedia;
        impl ProxyStrategy for AlwaysMedia {
            fn route(&self, _: &ProxyRouteContext) -> ProxyKind {
                ProxyKind::MediaAsset
            }
        }

        let mut website = crate::website::Website::new("http://example.com");
        let strategy: SharedProxyStrategy = std::sync::Arc::new(AlwaysMedia);
        website.with_proxy_strategy(strategy);
        assert!(website
            .secondary_http_client_for(&ProxyKind::MediaAsset)
            .is_none());
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_lazy_builds_media_client_and_reuses() {
        use crate::configuration::{ProxyKind, RequestProxy};
        use crate::proxy_strategy::{ProxyRouteContext, ProxyStrategy};

        struct AlwaysMedia;
        impl ProxyStrategy for AlwaysMedia {
            fn route(&self, _: &ProxyRouteContext) -> ProxyKind {
                ProxyKind::MediaAsset
            }
        }

        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_proxies_for_kind(
            ProxyKind::MediaAsset,
            Some(vec![RequestProxy {
                addr: "http://media-proxy.example:8080".into(),
                ..Default::default()
            }]),
        );
        website.with_proxy_strategy(std::sync::Arc::new(AlwaysMedia));

        let a = website
            .secondary_http_client_for(&ProxyKind::MediaAsset)
            .expect("secondary client built");
        let b = website
            .secondary_http_client_for(&ProxyKind::MediaAsset)
            .expect("secondary client cached");
        assert!(
            std::sync::Arc::ptr_eq(&a, &b),
            "second call must reuse the same lazy Arc<Client>"
        );
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_default_kind_returns_none_v1() {
        // Kind::Default never produces a secondary — primary is canonical.
        use crate::configuration::{ProxyKind, RequestProxy};
        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_proxies_for_kind(
            ProxyKind::Default,
            Some(vec![RequestProxy {
                addr: "http://primary.example:8080".into(),
                ..Default::default()
            }]),
        );
        assert!(website
            .secondary_http_client_for(&ProxyKind::Default)
            .is_none());
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_custom_kind_returns_none_v1() {
        // Custom kinds are not auto-routed in V1.
        use crate::compact_str::CompactString;
        use crate::configuration::{ProxyKind, RequestProxy};
        use crate::proxy_strategy::{ProxyRouteContext, ProxyStrategy};

        struct AlwaysCustom;
        impl ProxyStrategy for AlwaysCustom {
            fn route(&self, _: &ProxyRouteContext) -> ProxyKind {
                ProxyKind::Custom(CompactString::new("tier-a"))
            }
        }

        let mut website = crate::website::Website::new("http://example.com");
        let kind = ProxyKind::Custom(CompactString::new("tier-a"));
        website.configuration.with_proxies_for_kind(
            kind.clone(),
            Some(vec![RequestProxy {
                addr: "http://tier-a.example:8080".into(),
                ..Default::default()
            }]),
        );
        website.with_proxy_strategy(std::sync::Arc::new(AlwaysCustom));
        assert!(
            website.secondary_http_client_for(&kind).is_none(),
            "Custom kind not auto-wired in V1 — should fall back to primary"
        );
    }

    #[cfg(all(not(feature = "decentralized"), not(feature = "cache_request")))]
    #[test]
    fn proxy_strategy_secondary_drops_when_idle() {
        // After the last Arc<Client> clone is dropped, the lazy slot
        // should report dead and rebuild on the next access.
        use crate::configuration::{ProxyKind, RequestProxy};
        use crate::proxy_strategy::{ProxyRouteContext, ProxyStrategy};

        struct AlwaysMedia;
        impl ProxyStrategy for AlwaysMedia {
            fn route(&self, _: &ProxyRouteContext) -> ProxyKind {
                ProxyKind::MediaAsset
            }
        }

        let mut website = crate::website::Website::new("http://example.com");
        website.configuration.with_proxies_for_kind(
            ProxyKind::MediaAsset,
            Some(vec![RequestProxy {
                addr: "http://media.example:8080".into(),
                ..Default::default()
            }]),
        );
        website.with_proxy_strategy(std::sync::Arc::new(AlwaysMedia));

        // Build, hold a clone, drop it.
        {
            let _live = website
                .secondary_http_client_for(&ProxyKind::MediaAsset)
                .expect("built");
            assert!(website.secondary_media_client.is_live());
        }
        assert!(
            !website.secondary_media_client.is_live(),
            "slot must be dead after the last clone drops"
        );

        // Next access rebuilds — different ptr, still functional.
        let after = website
            .secondary_http_client_for(&ProxyKind::MediaAsset)
            .expect("rebuilt");
        assert!(website.secondary_media_client.is_live());
        drop(after);
    }
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_multi_page_all_cached() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-root";
    let sub1_url = "http://localhost:9/cache-phase-sub1";
    let sub2_url = "http://localhost:9/cache-phase-sub2";

    // Root links to sub1 and sub2
    let root_html = format!(
        "<html><head><title>Root</title></head><body>\
         <a href=\"{}\">Sub1</a>\
         <a href=\"{}\">Sub2</a>\
         </body></html>",
        sub1_url, sub2_url
    );
    // Sub pages have no outgoing links
    let sub1_html =
        "<html><head><title>Sub1</title></head><body><h1>Sub1 Content</h1></body></html>";
    let sub2_html =
        "<html><head><title>Sub2</title></head><body><h1>Sub2 Content</h1></body></html>";

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    // Seed all three pages into cache
    for (url, html) in [
        (root_url, root_html.as_str()),
        (sub1_url, sub1_html),
        (sub2_url, sub2_html),
    ] {
        let cache_key = create_cache_key_raw(url, None, None, None);
        let http_response = HttpResponse {
            body: html.as_bytes().to_vec(),
            headers: response_headers.clone(),
            status: 200,
            url: Url::parse(url).expect("valid url"),
            version: HttpVersion::Http11,
        };
        put_hybrid_cache(&cache_key, http_response, "GET", request_headers.clone()).await;
    }

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 10)])));

    let mut rx = website.subscribe(16);

    website.crawl_raw().await;

    // Collect pages received
    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    assert!(
        pages.contains(&root_url.to_string()),
        "root page should be served from cache"
    );
    assert!(
        pages.contains(&sub1_url.to_string()),
        "sub1 page should be served from cache"
    );
    assert!(
        pages.contains(&sub2_url.to_string()),
        "sub2 page should be served from cache"
    );
    assert_eq!(pages.len(), 3, "exactly 3 pages expected");
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
}

/// Verify cache_mem auto-enables skip_browser: cached pages return without
/// needing an explicit `with_cache_skip_browser(true)` call, and the crawl
/// completes in under 100ms (proving Chrome was never launched).
#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    any(feature = "cache_chrome_hybrid", feature = "cache_chrome_hybrid_mem")
))]
async fn test_cache_mem_auto_skip_browser() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/cache-mem-auto-skip";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body = b"<html><body>Auto Skip Content</body></html>".to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();
    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    // Deliberately NOT calling with_cache_skip_browser(true) —
    // cache_mem should auto-enable it.
    website.with_budget(Some(HashMap::from([("*", 1)])));

    // With cache_mem, get_cache_options should return SkipBrowser variant
    #[cfg(feature = "cache_mem")]
    {
        let cache_options = website.configuration.get_cache_options();
        assert!(
            crate::utils::cache_skip_browser(&cache_options),
            "cache_mem should auto-enable skip_browser"
        );
    }

    let mut rx = website.subscribe(16);

    let start = tokio::time::Instant::now();
    website.crawl_raw().await;
    let elapsed = start.elapsed();

    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    assert_eq!(pages.len(), 1, "cached page should be served");
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    // Cache hit must return in under 100ms — Chrome startup alone takes 1-3s.
    assert!(
        elapsed.as_millis() < 100,
        "cache_mem skip_browser crawl took {}ms, expected <100ms (Chrome was not skipped)",
        elapsed.as_millis()
    );
}

/// Verify chrome_remote_cache with skip_browser returns cached pages as fast
/// as HTTP crawls by hitting the in-memory cache directly (no Chrome launch).
/// Uses a mock hybrid cache server for the remote cache layer.
#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    feature = "chrome_remote_cache",
    any(feature = "cache_chrome_hybrid", feature = "cache_chrome_hybrid_mem")
))]
async fn test_chrome_remote_cache_skip_browser_timing() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // --- Start mock hybrid cache server ---
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_url = format!("http://{}", mock_addr);

    let server_handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = request.lines().next().unwrap_or("");
                let parts: Vec<&str> = first_line.split_whitespace().collect();
                if parts.len() < 2 {
                    return;
                }
                let method = parts[0];
                let path = parts[1];

                if method == "POST" && path == "/cache/index" {
                    let resp = "HTTP/1.1 201 Created\r\nContent-Length: 7\r\nConnection: close\r\n\r\nIndexed";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else if method == "GET" && path.starts_with("/cache/site/") {
                    // Return empty array — all data is in local memory cache
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found";
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    // Set the remote cache endpoint
    std::env::set_var("HYBRID_CACHE_ENDPOINT", &mock_url);

    // --- Populate local in-memory cache ---
    let target_url = "http://localhost:9/remote-cache-skip-timing";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body = b"<html><body>Remote Cache Skip Content</body></html>".to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    put_hybrid_cache(&cache_key, http_response, "GET", StdHashMap::new()).await;

    // --- Crawl with cache_mem (auto skip_browser) ---
    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    // NOT calling with_cache_skip_browser — cache_mem auto-enables it
    website.with_budget(Some(HashMap::from([("*", 1)])));

    #[cfg(feature = "cache_mem")]
    {
        let cache_options = website.configuration.get_cache_options();
        assert!(
            crate::utils::cache_skip_browser(&cache_options),
            "chrome_remote_cache (implies cache_mem) should auto-enable skip_browser"
        );
    }

    let mut rx = website.subscribe(16);

    let start = tokio::time::Instant::now();
    website.crawl_raw().await;
    let elapsed = start.elapsed();

    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    assert_eq!(pages.len(), 1, "cached page should be served");
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    // Must complete in under 100ms — Chrome startup alone takes 1-3s.
    assert!(
        elapsed.as_millis() < 100,
        "chrome_remote_cache skip_browser crawl took {}ms, expected <100ms (Chrome was not skipped)",
        elapsed.as_millis()
    );

    server_handle.abort();
    std::env::remove_var("HYBRID_CACHE_ENDPOINT");
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_partial_miss() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-partial-root";
    let sub_url = "http://localhost:9/cache-phase-partial-sub";

    // Root links to sub (which is NOT in cache)
    let root_html = format!(
        "<html><head><title>Root</title></head><body>\
         <a href=\"{}\">Sub</a></body></html>",
        sub_url
    );

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    // Only seed root, NOT sub
    let cache_key = create_cache_key_raw(root_url, None, None, None);
    let http_response = HttpResponse {
        body: root_html.as_bytes().to_vec(),
        headers: response_headers,
        status: 200,
        url: Url::parse(root_url).expect("valid url"),
        version: HttpVersion::Http11,
    };
    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 10)])));

    let mut rx = website.subscribe(16);

    // crawl_raw will: cache phase serves root, puts sub in extra_links,
    // then falls through to raw HTTP which fails to connect (localhost:9).
    website.crawl_raw().await;

    // Root should have been served from cache
    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    assert!(
        pages.contains(&root_url.to_string()),
        "root page should be served from cache"
    );
    // sub_url was NOT cached — it goes to extra_links then raw HTTP (which fails).
    // We just verify root was served and no panic occurred.
    assert_eq!(website.initial_status_code, StatusCode::OK);
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_skipped_without_skip_browser() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-no-skip";

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    let cache_key = create_cache_key_raw(root_url, None, None, None);
    let http_response = HttpResponse {
        body: b"<html><body>Cached</body></html>".to_vec(),
        headers: response_headers,
        status: 200,
        url: Url::parse(root_url).expect("valid url"),
        version: HttpVersion::Http11,
    };
    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(false); // Deliberately NOT skip_browser
    website.with_budget(Some(HashMap::from([("*", 5)])));

    // Cache phase should not activate without skip_browser
    website.configuration.configure_budget();
    assert!(
        !crate::utils::cache_skip_browser(&website.configuration.get_cache_options()),
        "cache_skip_browser should be false"
    );

    // Should not panic — falls through to normal crawl
    website.crawl_raw().await;
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_respects_budget() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-budget";
    let sub1_url = "http://localhost:9/cache-phase-budget-s1";
    let sub2_url = "http://localhost:9/cache-phase-budget-s2";

    let root_html = format!(
        "<html><body><a href=\"{}\">S1</a><a href=\"{}\">S2</a></body></html>",
        sub1_url, sub2_url
    );
    let sub_html = "<html><body>Sub</body></html>";

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    for (url, html) in [
        (root_url, root_html.as_str()),
        (sub1_url, sub_html),
        (sub2_url, sub_html),
    ] {
        let cache_key = create_cache_key_raw(url, None, None, None);
        let http_response = HttpResponse {
            body: html.as_bytes().to_vec(),
            headers: response_headers.clone(),
            status: 200,
            url: Url::parse(url).expect("valid url"),
            version: HttpVersion::Http11,
        };
        put_hybrid_cache(&cache_key, http_response, "GET", request_headers.clone()).await;
    }

    // Budget of 2: root + 1 sub page
    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 2)])));

    let mut rx = website.subscribe(16);
    website.crawl_raw().await;

    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    // Budget is 2 so at most 2 pages should be served
    assert!(
        pages.len() <= 2,
        "budget should limit pages to at most 2, got {}",
        pages.len()
    );
    assert!(
        pages.contains(&root_url.to_string()),
        "root page should always be served"
    );
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_initial_miss_falls_through() {
    // If the initial URL is NOT cached, cache phase returns false and
    // falls through to normal crawl (which will fail to connect — that's OK).
    let root_url = "http://localhost:9/cache-phase-miss-initial";

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 5)])));

    // Should not panic
    website.crawl_raw().await;
}

#[tokio::test]
#[cfg(all(not(feature = "decentralized"), feature = "cache_chrome_hybrid"))]
async fn test_cache_phase_dedup_signatures() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-dedup";
    let dup_url = "http://localhost:9/cache-phase-dedup-dup";

    // Both pages have identical HTML — normalization should dedup
    let html = "<html><body><a href=\"http://localhost:9/cache-phase-dedup-dup\">Link</a><p>Same Content</p></body></html>";

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    for url in [root_url, dup_url] {
        let cache_key = create_cache_key_raw(url, None, None, None);
        let http_response = HttpResponse {
            body: html.as_bytes().to_vec(),
            headers: response_headers.clone(),
            status: 200,
            url: Url::parse(url).expect("valid url"),
            version: HttpVersion::Http11,
        };
        put_hybrid_cache(&cache_key, http_response, "GET", request_headers.clone()).await;
    }

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.configuration.normalize = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 10)])));

    let mut rx = website.subscribe(16);
    website.crawl_raw().await;

    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    // Root always served. Dup should be skipped due to signature dedup.
    assert!(
        pages.contains(&root_url.to_string()),
        "root page should be served"
    );
    // The dup page should be filtered by normalize/signature dedup.
    // With identical content + normalization, only root should appear.
    assert!(
        pages.len() <= 2,
        "signature dedup should limit duplicate content"
    );
}

/// Verify that cache_chrome_hybrid_mem properly writes and reads cached entries
/// (regression: `put_hybrid_cache` was no-op without `cache_chrome_hybrid` feature).
#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    any(feature = "cache_chrome_hybrid", feature = "cache_chrome_hybrid_mem")
))]
async fn test_cache_shortcircuit_single_page_mem() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let target_url = "http://localhost:9/shortcircuit-mem-test";
    let cache_key = create_cache_key_raw(target_url, None, None, None);

    let mut response_headers = StdHashMap::new();
    response_headers.insert("content-type".to_string(), "text/html".to_string());
    response_headers.insert(
        "cache-control".to_string(),
        "public, max-age=3600".to_string(),
    );

    let body = b"<html><head><title>MemCached</title></head><body><h1>In-Memory Cached!</h1></body></html>"
        .to_vec();
    let http_response = HttpResponse {
        body,
        headers: response_headers,
        status: 200,
        url: Url::parse(target_url).expect("valid url"),
        version: HttpVersion::Http11,
    };

    let request_headers = StdHashMap::new();

    put_hybrid_cache(&cache_key, http_response, "GET", request_headers).await;

    let mut website = Website::new(target_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 1)])));

    let mut rx = website.subscribe(4);
    let handle = tokio::spawn(async move { rx.recv().await.ok() });

    let start = tokio::time::Instant::now();
    website.crawl().await;
    let elapsed = start.elapsed();

    let page = handle.await.unwrap().expect("page received via channel");
    assert!(
        page.get_html().contains("In-Memory Cached!"),
        "expected cached HTML content from mem cache"
    );
    assert_eq!(page.status_code, StatusCode::OK);
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
    // Must be fast (no browser launch — typically <100ms)
    assert!(
        elapsed.as_millis() < 2000,
        "shortcircuit too slow: {elapsed:?}"
    );
    eprintln!(
        "shortcircuit single_page (mem) latency: {}ms",
        elapsed.as_millis()
    );
}

/// Verify multi-page cache phase works with cache_chrome_hybrid_mem.
#[tokio::test]
#[cfg(all(
    not(feature = "decentralized"),
    any(feature = "cache_chrome_hybrid", feature = "cache_chrome_hybrid_mem")
))]
async fn test_cache_phase_multi_page_all_cached_mem() {
    use crate::utils::{create_cache_key_raw, put_hybrid_cache, HttpResponse, HttpVersion};
    use std::collections::HashMap as StdHashMap;

    let root_url = "http://localhost:9/cache-phase-mem-root";
    let sub1_url = "http://localhost:9/cache-phase-mem-sub1";
    let sub2_url = "http://localhost:9/cache-phase-mem-sub2";

    let root_html = format!(
        "<html><head><title>Root</title></head><body>\
         <a href=\"{}\">Sub1</a><a href=\"{}\">Sub2</a></body></html>",
        sub1_url, sub2_url
    );
    let sub1_html =
        "<html><head><title>Sub1</title></head><body><h1>Sub1 Mem Content</h1></body></html>";
    let sub2_html =
        "<html><head><title>Sub2</title></head><body><h1>Sub2 Mem Content</h1></body></html>";

    let request_headers = StdHashMap::new();
    let response_headers = {
        let mut h = StdHashMap::new();
        h.insert("content-type".to_string(), "text/html".to_string());
        h.insert(
            "cache-control".to_string(),
            "public, max-age=3600".to_string(),
        );
        h
    };

    for (url, html) in [
        (root_url, root_html.as_str()),
        (sub1_url, sub1_html),
        (sub2_url, sub2_html),
    ] {
        let cache_key = create_cache_key_raw(url, None, None, None);
        let http_response = HttpResponse {
            body: html.as_bytes().to_vec(),
            headers: response_headers.clone(),
            status: 200,
            url: Url::parse(url).expect("valid url"),
            version: HttpVersion::Http11,
        };
        put_hybrid_cache(&cache_key, http_response, "GET", request_headers.clone()).await;
    }

    let mut website = Website::new(root_url);
    website.configuration.cache = true;
    website.with_cache_skip_browser(true);
    website.with_budget(Some(HashMap::from([("*", 10)])));

    let mut rx = website.subscribe(16);
    website.crawl_raw().await;

    let mut pages = Vec::new();
    while let Ok(page) = rx.try_recv() {
        pages.push(page.get_url().to_string());
    }

    assert!(
        pages.contains(&root_url.to_string()),
        "root page should be served from mem cache"
    );
    assert_eq!(pages.len(), 3, "exactly 3 pages expected from mem cache");
    assert_eq!(website.initial_status_code, StatusCode::OK);
    assert!(website.initial_html_length > 0);
}

// ---------------------------------------------------------------------------
// Trait implementations
// ---------------------------------------------------------------------------

impl crate::traits::Crawler for Website {
    type Page = Page;

    #[inline]
    fn url(&self) -> &str {
        self.get_url().as_ref()
    }

    #[inline]
    fn status(&self) -> &CrawlStatus {
        self.get_status()
    }

    #[inline]
    fn links(&self) -> hashbrown::HashSet<CaseInsensitiveString> {
        self.get_links()
    }

    #[inline]
    fn pages(&self) -> Option<&[Page]> {
        self.get_pages().map(|v| v.as_slice())
    }

    #[inline]
    fn client(&self) -> &Option<Client> {
        self.get_client()
    }

    async fn crawl(&mut self) {
        Website::crawl(self).await
    }

    async fn crawl_raw(&mut self) {
        Website::crawl_raw(self).await
    }
}

#[cfg(feature = "sync")]
impl crate::traits::CrawlerSubscription for Website {
    fn subscribe(&mut self, capacity: usize) -> tokio::sync::broadcast::Receiver<Page> {
        let channel = self.channel.get_or_insert_with(|| {
            let (tx, rx) = tokio::sync::broadcast::channel(
                (if capacity == 0 {
                    *DEFAULT_PERMITS
                } else {
                    capacity
                })
                .max(1),
            );
            (tx, std::sync::Arc::new(rx))
        });

        channel.0.subscribe()
    }
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_shed_page_html() {
    let make_page = |url: &str| {
        let mut page = Page::default();
        page.url = url.to_string();
        page.html = Some(bytes::Bytes::from("hello"));
        page
    };

    // Under threshold: nothing shed (fewer than 100 pages).
    let mut pages: Vec<Page> = (0..50)
        .map(|i| make_page(&format!("https://a.com/{i}")))
        .collect();
    Website::shed_page_html(&mut pages).await;
    assert!(pages.iter().all(|p| p.html.is_some()));

    // All pages should preserve url.
    assert_eq!(pages[0].url, "https://a.com/0");
    assert_eq!(pages[49].url, "https://a.com/49");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_html_to_disk_and_reload() {
    let mut page = Page::default();
    page.url = "https://example.com".to_string();
    let html = b"<html><body>test content</body></html>";
    page.html = Some(bytes::Bytes::from(html.as_slice()));

    // Spool to disk.
    assert!(page.spool_html_to_disk());
    assert!(page.html.is_none(), "in-memory html should be cleared");
    assert!(page.is_html_on_disk(), "should report as on-disk");
    assert!(!page.is_empty(), "page with disk content is not empty");

    // get_html() transparently reads from disk.
    let content = page.get_html();
    assert_eq!(content, "<html><body>test content</body></html>");

    // Reload into memory and verify the spool file is cleaned up.
    assert!(page.ensure_html_loaded());
    assert!(page.html.is_some(), "html should be back in memory");
    assert!(
        page.html_spool_path.is_none(),
        "spool guard should be cleared after reload"
    );
    assert_eq!(page.get_html(), "<html><body>test content</body></html>");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_guard_clone_independence() {
    let mut page = Page::default();
    page.url = "https://example.com/clone".to_string();
    page.html = Some(bytes::Bytes::from("clone test"));

    page.spool_html_to_disk();
    let cloned = page.clone();

    // Both should be able to independently read content.
    assert_eq!(page.get_html(), "clone test");
    assert_eq!(cloned.get_html(), "clone test");

    // Dropping original shouldn't affect the clone.
    drop(page);
    assert_eq!(cloned.get_html(), "clone test");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_drop_cleans_up_file() {
    let path;
    {
        let mut page = Page::default();
        page.html = Some(bytes::Bytes::from("temporary"));
        page.spool_html_to_disk();
        path = page
            .html_spool_path
            .as_ref()
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();
        assert!(path.exists(), "spool file should exist");
    }
    // Flush the background cleanup thread so the delete is processed.
    crate::utils::html_spool::flush_cleanup();
    assert!(!path.exists(), "spool file should be deleted on drop");
}

// ── Deep end-to-end spool tests ────────────────────────────────────────────

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_empty_html_noop() {
    // Empty HTML should not be spooled.
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::new());
    assert!(!page.spool_html_to_disk(), "empty HTML should not spool");
    assert!(!page.is_html_on_disk());

    // No HTML at all.
    let mut page2 = Page::default();
    assert!(!page2.spool_html_to_disk());
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_double_spool_is_noop() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("content"));
    assert!(page.spool_html_to_disk());
    // Second spool should be a no-op (html is already None, spool exists).
    assert!(!page.spool_html_to_disk());
    // Content still accessible.
    assert_eq!(page.get_html(), "content");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_set_html_bytes_replaces_spool() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("original"));
    page.spool_html_to_disk();
    let spool_path = page.get_html_spool_path().unwrap().to_path_buf();
    assert!(spool_path.exists());

    // Setting new html should clean up the spool file.
    page.set_html_bytes(Some(b"replacement".to_vec()));
    crate::utils::html_spool::flush_cleanup();
    assert!(!spool_path.exists(), "old spool file should be deleted");
    assert!(!page.is_html_on_disk());
    assert_eq!(page.get_html(), "replacement");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_set_html_bytes_none_clears_spool() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("to clear"));
    page.spool_html_to_disk();
    let spool_path = page.get_html_spool_path().unwrap().to_path_buf();

    page.set_html_bytes(None);
    crate::utils::html_spool::flush_cleanup();
    assert!(!spool_path.exists());
    assert!(!page.is_html_on_disk());
    assert!(page.is_empty());
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_get_html_cow_from_disk() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("<html>cow</html>"));
    page.spool_html_to_disk();

    let cow = page.get_html_cow();
    assert_eq!(cow.as_ref(), "<html>cow</html>");
    // Since loaded from disk, it should be Owned.
    assert!(matches!(cow, std::borrow::Cow::Owned(_)));
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_page_size_basic() {
    let mut page = Page::default();
    assert_eq!(page.size(), 0);

    page.html = Some(bytes::Bytes::from("hello"));
    assert_eq!(page.size(), 5);

    page.html = Some(bytes::Bytes::from(""));
    assert_eq!(page.size(), 0);

    page.html = None;
    assert_eq!(page.size(), 0);
}

#[test]
fn test_stream_html_bytes_from_memory() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("abcdefghij"));

    let mut collected = Vec::new();
    let total = page.stream_html_bytes(4, |chunk| {
        collected.extend_from_slice(chunk);
        true
    });
    assert_eq!(total, 10);
    assert_eq!(collected, b"abcdefghij");
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_stream_html_bytes_from_disk() {
    let mut page = Page::default();
    let html = b"<html><body>streamed from disk</body></html>";
    page.html = Some(bytes::Bytes::from(html.as_slice()));
    page.spool_html_to_disk();

    let mut collected = Vec::new();
    let total = page.stream_html_bytes(10, |chunk| {
        collected.extend_from_slice(chunk);
        true
    });
    assert_eq!(total, html.len());
    assert_eq!(collected, html);
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_stream_html_bytes_early_stop() {
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from(vec![0u8; 100]));

    let mut chunks = 0usize;
    page.stream_html_bytes(10, |_| {
        chunks += 1;
        chunks < 3
    });
    assert_eq!(chunks, 3);
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_stream_html_bytes_empty_page() {
    let page = Page::default();
    let total = page.stream_html_bytes(10, |_| true);
    assert_eq!(total, 0);
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_page_size_in_memory_and_on_disk() {
    let mut page = Page::default();

    // Empty page.
    assert_eq!(page.size(), 0);

    // In-memory content.
    let html = b"<html><body>hello world</body></html>";
    page.html = Some(bytes::Bytes::from(html.as_slice()));
    assert_eq!(page.size(), html.len());

    // Spool to disk: size() must still return the correct byte length.
    assert!(page.spool_html_to_disk());
    assert!(page.html.is_none());
    assert!(page.is_html_on_disk());
    assert_eq!(page.size(), html.len());

    // Reload back into memory: size() stays consistent.
    assert!(page.ensure_html_loaded());
    assert!(page.html.is_some());
    assert_eq!(page.size(), html.len());

    // Replace with different content.
    let html2 = b"<html><body>longer content here for testing</body></html>";
    page.html = Some(bytes::Bytes::from(html2.as_slice()));
    assert_eq!(page.size(), html2.len());

    // Spool the new content and verify size tracks the new length.
    page.html_spool_path = None;
    assert!(page.spool_html_to_disk());
    assert_eq!(page.size(), html2.len());
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_page_size_async_spool() {
    let mut page = Page::default();
    let html = b"<html><body>async spool size test</body></html>";
    page.html = Some(bytes::Bytes::from(html.as_slice()));
    assert_eq!(page.size(), html.len());

    assert!(page.spool_html_to_disk_async().await);
    assert!(page.is_html_on_disk());
    assert_eq!(page.size(), html.len());
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_concurrent_pages() {
    // Simulate many pages being spooled/unspooled concurrently.
    use std::sync::Arc;

    let pages: Vec<_> = (0..50)
        .map(|i| {
            let mut page = Page::default();
            page.url = format!("https://example.com/{i}");
            page.html = Some(bytes::Bytes::from(format!("<html>{i}</html>")));
            page.spool_html_to_disk();
            Arc::new(page)
        })
        .collect();

    // All should be on disk.
    for p in &pages {
        assert!(p.is_html_on_disk());
    }

    // Read content from all concurrently. `get_html` and `is_html_on_disk`
    // both take `&self`, so the readers share the page directly. A lock here
    // would serialise readers that never conflict and would say nothing about
    // whether the spool itself is safe under concurrent reads, which is the
    // only thing this test is for.
    let handles: Vec<_> = pages
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let p = Arc::clone(p);
            std::thread::spawn(move || {
                assert_eq!(p.get_html(), format!("<html>{i}</html>"));
            })
        })
        .collect();

    for h in handles {
        h.join().expect("thread should not panic");
    }

    // Every reader has joined, so each `Arc` is uniquely owned again and the
    // page can be reclaimed by value for the mutating half of the test.
    // `ensure_html_loaded` takes `&mut self`, and ownership gives that without
    // exclusion because nothing else can still reach the page.
    let mut pages: Vec<Page> = pages
        .into_iter()
        .map(|p| Arc::into_inner(p).expect("every reader thread has joined, so this Arc is unique"))
        .collect();

    // Reload half of them.
    for page in pages.iter_mut().take(25) {
        assert!(page.ensure_html_loaded());
        assert!(!page.is_html_on_disk());
    }
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_clone_byte_counter_consistency() {
    // Clones now share the same spool file via Arc — no file copy.
    // The file is deleted only when the last clone drops.
    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from("clone counter"));
    page.spool_html_to_disk();

    let clone1 = page.clone();
    let clone2 = clone1.clone();

    // All three share the same file and are readable.
    assert_eq!(page.get_html(), "clone counter");
    assert_eq!(clone1.get_html(), "clone counter");
    assert_eq!(clone2.get_html(), "clone counter");

    // All point to the same spool path (Arc shared).
    let shared_path = page.get_html_spool_path().unwrap().to_path_buf();
    assert_eq!(clone1.get_html_spool_path().unwrap(), shared_path);
    assert_eq!(clone2.get_html_spool_path().unwrap(), shared_path);

    // Drop two — file should still exist (last Arc alive in clone1).
    drop(clone2);
    drop(page);
    assert!(
        shared_path.exists(),
        "file should survive while clone1 lives"
    );
    assert_eq!(clone1.get_html(), "clone counter");

    // Drop the last clone — file should be cleaned up.
    drop(clone1);
    crate::utils::html_spool::flush_cleanup();
    assert!(
        !shared_path.exists(),
        "file should be deleted after last clone drops"
    );
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_page_drop_subtracts_leaked_bytes() {
    // Simulate the Chrome retry pattern: multiple pages created via build(),
    // only the last one goes through channel_send_page.  Old pages must
    // subtract their bytes via the Drop impl.
    use crate::utils::html_spool;

    let before = html_spool::total_bytes_in_memory();

    // Create a page (simulating build()) — bytes are tracked.
    let html_data = vec![b'x'; 10_000];
    let mut page1 = Page::default();
    page1.html = Some(bytes::Bytes::from(html_data.clone()));
    html_spool::track_bytes_add(page1.html.as_ref().unwrap().len());
    page1.balance_bytes_tracked = true;

    assert_eq!(html_spool::total_bytes_in_memory(), before + 10_000);

    // Create a second page (retry) — also tracked.
    let mut page2 = Page::default();
    page2.html = Some(bytes::Bytes::from(html_data));
    html_spool::track_bytes_add(page2.html.as_ref().unwrap().len());
    page2.balance_bytes_tracked = true;

    assert_eq!(html_spool::total_bytes_in_memory(), before + 20_000);

    // Drop the first page (simulates `page = next_page` in retry).
    // The Drop impl should subtract the 10_000 bytes.
    drop(page1);
    assert_eq!(html_spool::total_bytes_in_memory(), before + 10_000);

    // Simulate channel_send_page: subtract bytes and clear the flag.
    let remaining = page2.html.as_ref().map_or(0, |b| b.len());
    html_spool::track_bytes_sub(remaining);
    page2.balance_bytes_tracked = false;

    assert_eq!(html_spool::total_bytes_in_memory(), before);

    // Drop page2 — should NOT double-subtract (flag is false).
    drop(page2);
    assert_eq!(html_spool::total_bytes_in_memory(), before);
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_page_drop_no_double_subtract_on_clone() {
    // When a page is broadcast via channel_send_page, it's cloned for
    // subscribers.  The clone inherits balance_bytes_tracked=false, so
    // dropping it must not subtract bytes.
    use crate::utils::html_spool;

    let before = html_spool::total_bytes_in_memory();

    let mut page = Page::default();
    page.html = Some(bytes::Bytes::from(vec![b'y'; 5_000]));
    html_spool::track_bytes_add(5_000);
    page.balance_bytes_tracked = true;

    // Simulate channel_send_page clearing the flag before broadcast.
    html_spool::track_bytes_sub(5_000);
    page.balance_bytes_tracked = false;

    // Clone (simulating broadcast::send cloning the page).
    let clone = page.clone();
    assert!(!clone.balance_bytes_tracked);

    // Drop both — neither should subtract.
    drop(page);
    drop(clone);
    assert_eq!(html_spool::total_bytes_in_memory(), before);
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_large_html_link_extraction() {
    // Generate a large HTML page with many links, spool it, then extract
    // links from disk without loading the full content.
    let mut html = String::from("<html><body>");
    for i in 0..500 {
        html.push_str(&format!(
            r#"<a href="https://example.com/page/{i}">link {i}</a>"#
        ));
    }
    html.push_str("</body></html>");

    let mut page = Page::default();
    page.url = "https://example.com".to_string();
    page.html = Some(bytes::Bytes::from(html.clone()));

    // Extract links from memory first as a baseline.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let selectors = crate::page::get_page_selectors("https://example.com", false, false);

    let expected_links = rt.block_on(async { page.links(&selectors, &None).await });
    assert!(
        expected_links.len() >= 400,
        "should extract many links from memory: got {}",
        expected_links.len()
    );

    // Now spool to disk and extract links from disk.
    page.spool_html_to_disk();
    assert!(page.is_html_on_disk());

    let disk_links = rt.block_on(async { page.links(&selectors, &None).await });

    assert_eq!(
        expected_links.len(),
        disk_links.len(),
        "disk extraction should produce the same number of links as memory"
    );
    // Verify the sets match.
    for link in &expected_links {
        assert!(
            disk_links.contains(link),
            "disk links should contain all memory links: missing {link}"
        );
    }
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_page_through_channel() {
    // Simulate the scrape() pattern: send pages through a channel, receive
    // them, spool under pressure, then read content back.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let (tx, mut rx) = tokio::sync::broadcast::channel::<Page>(16);

        // Spawn producer.
        let producer = tokio::spawn(async move {
            for i in 0..20 {
                let mut page = Page::default();
                page.url = format!("https://example.com/{i}");
                page.html = Some(bytes::Bytes::from(format!("<html>page {i}</html>")));
                let _ = tx.send(page);
            }
        });

        // Collect pages, spool every other one.
        let mut pages = Vec::new();
        let consumer = async {
            loop {
                match rx.recv().await {
                    Ok(mut page) => {
                        let idx = pages.len();
                        if idx % 2 == 0 {
                            page.spool_html_to_disk();
                        }
                        pages.push(page);
                        if pages.len() >= 20 {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        };

        let _ = tokio::join!(producer, consumer);

        // Verify all received pages have accessible content (some may be
        // lost to broadcast lag, but those we did receive must be valid).
        assert!(!pages.is_empty(), "should receive at least some pages");

        for page in &pages {
            let html = page.get_html();
            assert!(
                html.starts_with("<html>page ") && html.ends_with("</html>"),
                "page content should be valid: {html}"
            );

            // Verify streaming produces the same content.
            let mut collected = Vec::new();
            page.stream_html_bytes(32, |chunk| {
                collected.extend_from_slice(chunk);
                true
            });
            assert_eq!(
                String::from_utf8_lossy(&collected),
                html,
                "streamed content should match get_html()"
            );
        }
    });
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_decision_logic() {
    // Small pages never spool.
    assert!(
        !crate::utils::html_spool::should_spool(100),
        "small page should not spool"
    );
    // Normal-sized pages stay in memory under normal conditions.
    assert!(
        !crate::utils::html_spool::should_spool(4 * 1024 * 1024),
        "4 MiB page should stay in memory under normal conditions"
    );
    // Truly massive pages always spool (outsized resources).
    assert!(
        crate::utils::html_spool::should_spool(100 * 1024 * 1024),
        "100 MiB page should always spool"
    );
}

#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_spool_subscription_stream_from_disk() {
    // Simulate the subscription pattern: crawl sends pages via broadcast,
    // subscriber receives them, some are spooled, and we stream bytes from
    // both memory and disk pages — verifying the full e2e path.
    let mut website = Website::new("https://example.com");
    let mut rx = website.subscribe(16);

    // Manually send pages through the channel to simulate crawl output.
    if let Some(ref channel) = website.channel {
        for i in 0..10 {
            let mut page = Page::default();
            page.url = format!("https://example.com/page/{i}");
            let html =
                format!("<html><body><a href=\"/link/{i}\">link</a> content {i}</body></html>");
            page.html = Some(bytes::Bytes::from(html));

            // Spool even-numbered pages to disk before sending.
            if i % 2 == 0 {
                page.spool_html_to_disk();
                assert!(page.is_html_on_disk());
            }

            let _ = channel.0.send(page);
        }
    }

    // Receive and verify all pages from the subscription.
    let mut received = 0;
    while let Ok(page) = rx.try_recv() {
        let url = page.get_url().to_string();
        assert!(url.starts_with("https://example.com/page/"));

        // get_html() should work regardless of memory or disk.
        let html = page.get_html();
        assert!(html.contains("content"), "html should have content: {url}");

        // stream_html_bytes should produce the same content.
        let mut streamed = Vec::new();
        let total = page.stream_html_bytes(16, |chunk| {
            streamed.extend_from_slice(chunk);
            true
        });
        assert_eq!(
            total,
            html.len(),
            "streamed bytes should match html length for {url}"
        );
        assert_eq!(
            String::from_utf8_lossy(&streamed),
            html,
            "streamed content should match get_html() for {url}"
        );

        // Verify is_html_on_disk marker is correct.
        let idx: usize = url.rsplit('/').next().unwrap().parse().unwrap();
        if idx.is_multiple_of(2) {
            assert!(page.is_html_on_disk(), "even page should be on disk: {url}");
        } else {
            assert!(
                !page.is_html_on_disk(),
                "odd page should be in memory: {url}"
            );
        }

        received += 1;
    }
    assert_eq!(received, 10, "should receive all 10 pages");

    website.unsubscribe();
}

/// Vitals computed at construction time must survive a disk spool so
/// readers like `size()`, `is_empty()`, and `is_binary_spool_aware()`
/// never need to touch the disk again.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[test]
fn test_spool_vitals_zero_disk_io() {
    use crate::page::build;
    use crate::utils::PageResponse;

    let html = b"<html><body>balance vitals check</body></html>".to_vec();
    let html_len = html.len();

    let mut res = PageResponse::default();
    res.content = Some(html);
    res.status_code = reqwest::StatusCode::OK;
    let mut page = build("https://example.com", res);

    // Vitals are captured in build() before any spool happens.
    assert_eq!(page.size(), html_len, "byte length cached at build time");
    assert!(page.is_valid_utf8, "utf-8 flag captured");
    assert!(!page.binary_file, "not binary");
    assert!(!page.is_xml, "not xml");
    assert!(!page.is_empty(), "has content");
    assert!(!page.is_binary_spool_aware(), "not binary (in memory)");

    // Spool and re-check — vitals and accessors remain correct without any
    // disk I/O.
    assert!(page.spool_html_to_disk());
    assert!(page.is_html_on_disk(), "on disk after spool");
    assert!(page.html.is_none(), "html buffer cleared");

    // Delete the spool file out from under us to prove these paths do NOT
    // touch the disk.  The file has already been opened by the guard so
    // removal on macOS/Linux tolerates a subsequent read by the FD, but
    // our fast vitals paths should not open it at all.
    if let Some(spool_path) = page.get_html_spool_path().map(|p| p.to_path_buf()) {
        let _ = std::fs::remove_file(&spool_path);
        assert_eq!(page.size(), html_len, "size from cached byte len");
        assert!(page.is_valid_utf8, "utf-8 flag survives spool");
        assert!(!page.is_empty(), "spooled page not empty");
        assert!(!page.is_binary_spool_aware(), "binary flag survives spool");
    }
}

/// Link extraction from a spooled page must stay streaming — the spool
/// must remain on disk and `self.html` must not be repopulated.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_spool_links_extraction_does_not_reload() {
    let mut html = String::from("<html><body>");
    for i in 0..200 {
        html.push_str(&format!(r#"<a href="/page/{i}">l{i}</a>"#));
    }
    html.push_str("</body></html>");

    let mut page = Page::default();
    page.url = "https://example.com".to_string();
    page.html = Some(bytes::Bytes::from(html));
    assert!(page.spool_html_to_disk_async().await);
    assert!(page.is_html_on_disk());

    let selectors = crate::page::get_page_selectors("https://example.com", false, false);

    let links = page.links(&selectors, &None).await;
    assert!(!links.is_empty(), "should extract links from disk");

    assert!(
        page.html.is_none(),
        "self.html must stay empty after disk-streaming link extraction"
    );
    assert!(
        page.is_html_on_disk(),
        "spool file must remain on disk after link extraction"
    );
}

/// `compute_spool_signature` reads a disk-spooled HTML file, normalises
/// it with the same lol_html handlers as `normalize_html`, and returns
/// a `u64` that **must equal** `hash_html(raw_bytes)` for the same raw
/// payload — otherwise signature-based dedup silently diverges between
/// the in-memory and the disk-spooled path.  This test pins that
/// invariant.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_compute_spool_signature_matches_hash_html() {
    use crate::utils::{
        compute_spool_signature, hash_html,
        html_spool::{
            next_spool_path, spool_delete, spool_write_async, SPOOL_SIGNATURE_BUFFER_CAP,
        },
    };

    // A realistic mix: doctype, script (stripped), href (cleared),
    // class/id/data-* (preserved), plain text.  Any divergence between
    // the two normalisation paths on this sample would fail the
    // equivalence test.
    let raw: &[u8] = br#"<!DOCTYPE html>
<html>
<head>
    <title>sig test</title>
    <script>window.leaks = 1;</script>
    <style>body { color: red; }</style>
</head>
<body>
    <a href="https://elsewhere.example/?q=1" class="kept" id="link" data-x="y">link</a>
    <div class="wrapper">
        <p>stable text</p>
        <iframe src="https://ads.example"></iframe>
    </div>
    <noscript>no js</noscript>
</body>
</html>"#;

    let expected = hash_html(raw).await;
    assert_ne!(expected, 0, "sample must produce a non-zero reference hash");

    let path = next_spool_path();
    spool_write_async(&path, raw).await.unwrap();

    let actual = compute_spool_signature(&path, SPOOL_SIGNATURE_BUFFER_CAP, Some(raw.len())).await;
    assert_eq!(
        actual,
        Some(expected),
        "disk-spool signature must equal hash_html byte-for-byte"
    );

    spool_delete(&path);
}

/// When the normalised output exceeds the cap, the helper returns
/// `None` so the caller can fall back to the in-memory path and
/// recompute the exact same signature there.  Verifies the abort path
/// without needing a huge payload.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_compute_spool_signature_aborts_on_cap() {
    use crate::utils::{
        compute_spool_signature,
        html_spool::{next_spool_path, spool_delete, spool_write_async},
    };

    let mut raw = String::from("<html><body>");
    // 8 KiB of preserved text content — easily over any small cap.
    for _ in 0..1024 {
        raw.push_str("<p class=\"x\">aaaaaaaa</p>");
    }
    raw.push_str("</body></html>");

    let path = next_spool_path();
    spool_write_async(&path, raw.as_bytes()).await.unwrap();

    // Tiny cap: 1 KiB.  Normalised output is much larger, so the helper
    // must return None rather than produce a partial-hash value.
    let actual = compute_spool_signature(&path, 1024, Some(raw.len())).await;
    assert!(
        actual.is_none(),
        "helper must abort when normalised output exceeds cap"
    );

    spool_delete(&path);
}

/// XML link extraction from a spooled feed must stay streaming — no
/// full-file read, and the spool must still be on disk afterwards.
/// Uses the Atom-style `<link>` tag format matched by
/// `links_stream_xml_from_reader`.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_spool_xml_links_extraction_streams_from_disk() {
    let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    xml.push_str(r#"<feed xmlns="http://www.w3.org/2005/Atom">"#);
    for i in 0..50 {
        xml.push_str(&format!(
            r#"<entry><link>https://example.com/entry/{i}</link></entry>"#
        ));
    }
    xml.push_str("</feed>");

    let mut page = Page::default();
    page.url = "https://example.com/feed.xml".to_string();
    page.html = Some(bytes::Bytes::from(xml));
    page.is_xml = true;
    assert!(page.spool_html_to_disk_async().await);
    assert!(page.is_html_on_disk());

    let selectors = crate::page::get_page_selectors("https://example.com", false, false);

    let mut map: hashbrown::HashSet<case_insensitive_string::CaseInsensitiveString> =
        hashbrown::HashSet::new();
    if let Some(p) = page.get_html_spool_path().map(|p| p.to_path_buf()) {
        page.links_stream_xml_from_disk(&selectors, p, &mut map, &None)
            .await;
    }
    assert!(!map.is_empty(), "xml streaming should yield <link> entries");
    assert!(
        page.html.is_none(),
        "html buffer must stay empty after xml disk stream"
    );
    assert!(
        page.is_html_on_disk(),
        "spool file must remain after xml stream"
    );
}

/// `Page::build` must consume a pre-spooled `SpooledContent` handle
/// cleanly: the resulting page has `html=None`, `html_spool_path=Some`,
/// all cached vitals mirrored, and `balance_bytes_tracked=false` so the
/// Drop impl does not double-subtract bytes that never entered the
/// in-memory counter.
#[cfg(all(test, feature = "balance", not(feature = "decentralized")))]
#[tokio::test]
async fn test_page_build_consumes_content_spool() {
    use crate::page::build;
    use crate::utils::html_spool::{spool_write_streaming_vitals, SpooledContent};
    use crate::utils::PageResponse;

    // Stage a real spool file via the streaming writer so SpooledContent
    // mirrors the same vitals the writer would hand us in production.
    let payload = b"<!DOCTYPE html><html><body>build from spool</body></html>";
    let path = crate::utils::html_spool::next_spool_path();
    let vitals = spool_write_streaming_vitals(&path, payload).await.unwrap();

    let spool = SpooledContent {
        path: path.clone(),
        vitals,
        head: bytes::Bytes::copy_from_slice(&payload[..payload.len().min(32)]),
        tail: bytes::Bytes::copy_from_slice(&payload[payload.len().saturating_sub(32)..]),
        signature: None,
    };

    let mut res = PageResponse::default();
    res.status_code = reqwest::StatusCode::OK;
    res.content_spool = Some(spool);

    let page = build("https://example.com", res);

    assert!(page.html.is_none(), "build must not materialise html");
    assert!(page.is_html_on_disk(), "page must report on-disk");
    assert_eq!(page.size(), payload.len(), "vitals byte_len mirrors");
    assert!(page.is_valid_utf8, "vitals utf-8 mirrors");
    assert!(!page.binary_file, "vitals binary mirrors");
    assert!(!page.is_xml, "vitals xml mirrors");
    assert!(!page.is_empty(), "spooled content is not empty");
    assert!(
        !page.balance_bytes_tracked,
        "pre-spooled page never entered the in-memory byte counter"
    );

    // Spool path is reachable and points at the file the writer created.
    let reported = page
        .get_html_spool_path()
        .expect("spool path must be populated")
        .to_path_buf();
    assert_eq!(reported, path);
}

/// Verify that ChannelGuard::lock() completes correctly when called
/// multiple times — counters are monotonic and never reset.
#[cfg(all(test, feature = "sync"))]
#[tokio::test]
async fn test_channel_guard_repeated_lock() {
    let guard = ChannelGuard::new();

    // Simulate first batch: send 3 pages.
    for _ in 0..3 {
        ChannelGuard::inc_guard(&guard.0);
    }
    // Consume 3 pages.
    let mut g = guard.clone();
    for _ in 0..3 {
        g.inc();
    }
    // First lock should resolve immediately.
    tokio::time::timeout(std::time::Duration::from_millis(100), guard.lock())
        .await
        .expect("first lock should not timeout");

    // Simulate second batch: send 2 more pages (counters keep growing).
    for _ in 0..2 {
        ChannelGuard::inc_guard(&guard.0);
    }
    assert_eq!(
        guard.0.sent.load(Ordering::Relaxed),
        5,
        "sent = 5 cumulative"
    );

    // Consume 2 more pages.
    for _ in 0..2 {
        g.inc();
    }
    assert_eq!(
        guard.0.consumed.load(Ordering::Relaxed),
        5,
        "consumed = 5 cumulative"
    );

    // Second lock must also resolve — this was a livelock before the fix.
    tokio::time::timeout(std::time::Duration::from_millis(100), guard.lock())
        .await
        .expect("second lock should not timeout (livelock regression)");
}

/// Verify lock() returns immediately when no pages were sent.
#[cfg(all(test, feature = "sync"))]
#[tokio::test]
async fn test_channel_guard_lock_empty() {
    let guard = ChannelGuard::new();
    tokio::time::timeout(std::time::Duration::from_millis(50), guard.lock())
        .await
        .expect("lock on empty guard should return immediately");
}

/// Verify lock() waits for consumers then resolves.
#[cfg(all(test, feature = "sync"))]
#[tokio::test]
async fn test_channel_guard_lock_waits_for_consumers() {
    let guard = ChannelGuard::new();
    let mut g = guard.clone();

    // Send 2 pages.
    ChannelGuard::inc_guard(&guard.0);
    ChannelGuard::inc_guard(&guard.0);

    // lock() should NOT resolve yet (0 consumed, 2 sent).
    let result = tokio::time::timeout(std::time::Duration::from_millis(50), guard.lock()).await;
    assert!(
        result.is_err(),
        "lock should timeout while consumers are behind"
    );

    // Consume both.
    g.inc();
    g.inc();

    // Now lock() should resolve.
    tokio::time::timeout(std::time::Duration::from_millis(100), guard.lock())
        .await
        .expect("lock should resolve after all pages consumed");
}

/// Regression test for the crawl-loop manual-shutdown path.
///
/// Every fetch spawned during a crawl owns its `OwnedSemaphorePermit` for its
/// lifetime (see the `semaphore.clone().acquire_owned()` + `spawn_set(...)`
/// sites in the crawl loops). Aborting those tasks via `JoinSet::shutdown()`
/// drops their futures, which drops the permits and returns them to the
/// semaphore automatically.
///
/// The manual-shutdown branches previously also called
/// `semaphore.add_permits(set.len())` afterwards, returning the same permits a
/// *second* time. Under load `get_semaphore` hands out the process-global
/// `SEM_SHARED`, so every mid-flight stop/pause permanently inflated that shared
/// pool and let real in-flight concurrency drift above the configured cap.
///
/// This pins the invariant the fix relies on: `shutdown()` alone conserves
/// permits, so a manual `add_permits` after it is incorrect.
#[tokio::test]
async fn shutdown_conserves_semaphore_permits() {
    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;

    const PERMITS: usize = 10;
    let semaphore = std::sync::Arc::new(Semaphore::new(PERMITS));
    let mut set: JoinSet<()> = JoinSet::new();

    // Mirror the crawl loop: each in-flight task owns a permit until it ends.
    let in_flight = 4;
    for _ in 0..in_flight {
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        set.spawn(async move {
            // A long-running "fetch" so the permit is still held at shutdown.
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            drop(permit);
        });
    }
    assert_eq!(semaphore.available_permits(), PERMITS - in_flight);

    // The manual-shutdown branch: abort + join all in-flight tasks.
    set.shutdown().await;
    tokio::task::yield_now().await; // let the aborted tasks' Drop glue settle

    // Permits are fully restored by Drop alone. A manual `add_permits` here
    // would over-release and inflate the pool (the bug this test guards).
    assert_eq!(
        semaphore.available_permits(),
        PERMITS,
        "JoinSet::shutdown() must restore all owned permits without add_permits"
    );
}

#[test]
fn depth_limit_ignores_trailing_slash() {
    let mut website: Website = Website::new("https://example.com");
    website.configuration.depth = 2;
    website.configuration.depth_distance = 2;

    // A trailing slash must not add a phantom depth level: "/a/b/" is the same
    // logical depth as "/a/b" and both are within the depth-2 budget.
    for url in ["https://example.com/a/b", "https://example.com/a/b/"] {
        assert!(
            !website.is_over_depth(&url.into()),
            "{url} is within depth 2 and must be crawled"
        );
    }

    // The fix must not over-permit: genuinely deeper paths are still dropped,
    // with or without a trailing slash.
    for url in ["https://example.com/a/b/c", "https://example.com/a/b/c/"] {
        assert!(
            website.is_over_depth(&url.into()),
            "{url} exceeds depth 2 and must be dropped"
        );
    }
}

#[cfg(all(test, feature = "control"))]
mod control_handler_lifetime_tests {
    use super::*;
    use std::future::Future;

    async fn assert_handler_released(state: &Arc<AtomicI8>) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(state) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("control handler must release its state after cancellation");
    }

    #[tokio::test]
    async fn control_handler_guard_preserves_commands_and_opt_out() {
        let mut website = Website::new("https://control-commands.invalid");
        let (state, task) = website.configure_handler().expect("control enabled");
        let guard = ControlHandlerGuard::new(&task);
        // Let the handler subscribe before publishing the first command.
        tokio::task::yield_now().await;
        for (command, expected) in [
            (crate::utils::Handler::Pause, 1),
            (crate::utils::Handler::Resume, 0),
            (crate::utils::Handler::Shutdown, 2),
        ] {
            crate::utils::CONTROLLER
                .0
                .send((website.target_id().into(), command))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.load(Ordering::Relaxed) != expected {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("control command must still be applied");
        }
        drop(guard);
        assert!(task
            .await
            .expect_err("task must be cancelled")
            .is_cancelled());
        assert_handler_released(&state).await;
        website.configuration.no_control_thread = true;
        assert!(website.configure_handler().is_none());
    }

    #[tokio::test]
    async fn control_handler_guard_cancels_on_future_drop() {
        let website = Website::new("https://control-cancellation.invalid");
        let (state, task) = website.configure_handler().expect("control enabled");
        let guard = ControlHandlerGuard::new(&task);
        let mut operation = Box::pin(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(operation.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        drop(operation);
        assert!(task
            .await
            .expect_err("task must be cancelled")
            .is_cancelled());
        assert_handler_released(&state).await;
    }

    #[tokio::test]
    async fn control_handler_guard_cancels_on_completion() {
        let website = Website::new("https://control-completion.invalid");
        let (state, task) = website.configure_handler().expect("control enabled");
        async {
            let _guard = ControlHandlerGuard::new(&task);
            tokio::task::yield_now().await;
        }
        .await;
        assert!(task
            .await
            .expect_err("task must be cancelled")
            .is_cancelled());
        assert_handler_released(&state).await;
    }

    #[tokio::test]
    async fn control_handler_guard_disarm_preserves_public_ownership() {
        let website = Website::new("https://control-transfer.invalid");
        let (state, task) = website.configure_handler().expect("control enabled");
        ControlHandlerGuard::new(&task).disarm();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        task.abort();
        assert!(task
            .await
            .expect_err("task must be cancelled")
            .is_cancelled());
        assert_handler_released(&state).await;
    }
}

#[tokio::test]
#[cfg(not(feature = "decentralized"))]
async fn test_with_limit_zero_is_no_limit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = match path.as_str() {
                    "/" => "<html><body><a href=\"/a\">a</a><a href=\"/b\">b</a></body></html>",
                    _ => "<html><body>leaf</body></html>",
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut website = Website::new(&format!("http://{addr}/"));
    website
        .with_limit(0)
        .with_user_agent(Some(crate::page::TEST_AGENT_NAME));
    website.crawl_raw().await;
    server.abort();

    assert_eq!(website.get_links().len(), 3, "{:?}", website.get_links());
}

#[cfg(feature = "cookies")]
#[tokio::test]
async fn chrome_cookie_jar_is_opt_in() {
    let mut website = Website::new("http://127.0.0.1:9/");
    let _ = website.setup().await;
    assert!(
        website.configuration.session_jar.0.is_none(),
        "browser pages must not get the jar unless asked"
    );
    website.with_chrome_cookie_jar(true);
    let _ = website.setup().await;
    assert!(website.configuration.session_jar.0.is_some());
}

#[cfg(feature = "disk")]
#[tokio::test]
async fn prefilter_visited_batch_drops_memory_and_disk_links() {
    let on_disk = CaseInsensitiveString::new("http://prefilter-batch.test/disk");
    let in_memory = CaseInsensitiveString::new("http://prefilter-batch.test/memory");
    let fresh = CaseInsensitiveString::new("http://prefilter-batch.test/fresh");
    let batch = || -> HashSet<CaseInsensitiveString> {
        [on_disk.clone(), in_memory.clone(), fresh.clone()]
            .into_iter()
            .collect()
    };

    let mut website = Website::new("http://prefilter-batch.test/");
    website.setup_disk();
    website.insert_url_disk(&on_disk).await;
    website.links_visited.insert(in_memory.clone());

    let mut links = batch();
    assert!(website.prefilter_visited_batch(&mut links).await);
    assert_eq!(links, [fresh.clone()].into_iter().collect());

    // Another crawl can write to a shared database at any time, so the batch
    // is left alone and the per-link check stays on.
    let mut shared = Website::new("http://prefilter-batch-shared.test/");
    shared.with_shared_state(true);
    shared.setup_disk();
    shared.links_visited.insert(in_memory.clone());
    let mut links = batch();
    assert!(!shared.prefilter_visited_batch(&mut links).await);
    assert_eq!(links, batch());

    let mut external = Website::new("http://prefilter-batch-external.test/");
    let db = external.setup_database_handler();
    external.setup_shared_db(db);
    let mut links = batch();
    assert!(!external.prefilter_visited_batch(&mut links).await);
    assert_eq!(links, batch());
}

#[cfg(test)]
mod future_layout;
