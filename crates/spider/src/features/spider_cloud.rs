//! Runs a crawl through [Spider Cloud](https://spider.cloud).
//!
//! [`SpiderCloudEngine`] is a [`HttpFetchEngine`], so the crawl loop keeps
//! its own link extraction, limits, retries, callbacks and redirect
//! handling. Only the fetch of each page changes:
//!
//! - `Api` sends every page to the API.
//! - `Smart` and `Fallback` fetch through the proxy, and send a page to the
//!   API when [`SpiderCloudConfig::should_fallback`] says it was blocked.
//! - `Proxy` never uses this engine.
//!
//! Links are always read from HTML. A page is converted to the requested
//! return format after its links are extracted.

use crate::client::{Client, StatusCode};
use crate::configuration::{SpiderCloudConfig, SpiderCloudMode, SpiderCloudReturnFormat};
use crate::fetch_engine::{EngineError, EngineRequest, EngineResponse, HttpFetchEngine};
use crate::page::Page;
use crate::utils::PageResponse;
use std::sync::Arc;
use std::time::Duration;

/// How long one API call may take. A page that needs a browser is slow.
const API_TIMEOUT: Duration = Duration::from_secs(180);
/// Tries for an API call that is rate limited or briefly unavailable.
const API_ATTEMPTS: u32 = 3;
/// The longest error text kept from an API response.
const MAX_ERROR_LEN: usize = 200;

/// Why Spider Cloud refused a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiderCloudError {
    /// The HTTP status of the API response, or 0 when no response came back.
    pub status: u16,
    /// What the API said.
    pub message: String,
}

impl SpiderCloudError {
    /// The key was refused, or the account has no credits left. No later
    /// request in the same crawl can succeed.
    pub fn is_account_error(&self) -> bool {
        matches!(self.status, 401 | 402)
    }

    /// Build the error from an API response body.
    pub(crate) fn from_body(status: u16, body: &[u8]) -> Self {
        let message = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                ["error", "message"]
                    .iter()
                    .find_map(|k| v.get(k).and_then(|m| m.as_str()).map(String::from))
            })
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());

        Self {
            status,
            message: message.chars().take(MAX_ERROR_LEN).collect(),
        }
    }
}

impl std::fmt::Display for SpiderCloudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            401 => write!(f, "Spider Cloud refused the API key")?,
            402 => write!(f, "the Spider Cloud account has no credits left")?,
            0 => write!(f, "Spider Cloud could not be reached")?,
            status => write!(f, "Spider Cloud answered {status}")?,
        }
        if self.message.is_empty() {
            Ok(())
        } else {
            write!(f, ": {}", self.message)
        }
    }
}

impl std::error::Error for SpiderCloudError {}

/// The account error of a crawl, shared by every clone of a `Website`.
pub(crate) type SharedCloudError = Arc<arc_swap::ArcSwapOption<SpiderCloudError>>;

/// Fetches the pages of one crawl through Spider Cloud.
pub(crate) struct SpiderCloudEngine {
    /// The caller's settings.
    config: SpiderCloudConfig,
    /// The same settings, asking the API for HTML so links can be read.
    api_config: SpiderCloudConfig,
    /// The crawl's own client, which sends through the proxy.
    proxied: Client,
    /// A client for API calls. It never goes through the proxy. `None` when
    /// it could not be built, and then every API call fails.
    api: Option<Client>,
    /// Set once the account is refused.
    error: SharedCloudError,
}

impl SpiderCloudEngine {
    /// Create the engine for one crawl.
    pub(crate) fn new(
        config: &SpiderCloudConfig,
        proxied: Client,
        error: SharedCloudError,
    ) -> Self {
        let api = crate::client::ClientBuilder::new()
            .timeout(API_TIMEOUT)
            .build()
            .ok();
        #[cfg(feature = "cache_request")]
        let api = api.map(|api| reqwest_middleware::ClientBuilder::new(api).build());

        let mut api_config = config.clone();
        api_config.return_format = SpiderCloudReturnFormat::Raw;
        api_config.return_formats = None;
        if let Some(extra) = api_config.extra_params.as_mut() {
            extra.retain(|name, _| name != "return_format");
        }

        Self {
            config: config.clone(),
            api_config,
            proxied,
            api,
            error,
        }
    }

    /// Fetch one page from the API, waiting out a rate limit.
    async fn fetch_api(&self, url: &str) -> Result<PageResponse, SpiderCloudError> {
        let Some(api) = self.api.as_ref() else {
            return Err(SpiderCloudError {
                status: 0,
                message: "the API client could not be built".into(),
            });
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            match crate::utils::request_spider_cloud(url, &self.api_config, api).await {
                Err(err) if matches!(err.status, 429 | 503) && attempt < API_ATTEMPTS => {
                    tokio::time::sleep(crate::utils::backoff::backoff_delay(
                        attempt - 1,
                        1_000,
                        10_000,
                    ))
                    .await;
                }
                Err(err) => {
                    log::warn!("{url}: {err}");
                    if err.is_account_error() {
                        self.error.store(Some(Arc::new(err.clone())));
                    }
                    return Err(err);
                }
                ok => return ok,
            }
        }
    }
}

/// Whether this may be the proxy refusing the account, not the site's answer.
/// The two look the same for an `http` page. The API then says which it is.
fn proxy_may_refuse(url: &str, status: StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 402 | 407)
        && url
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
}

/// Hand a page response to the crawl loop.
fn into_engine_response(res: PageResponse) -> EngineResponse {
    let body = res.content.unwrap_or_default();
    EngineResponse {
        status_code: res.status_code,
        final_url: res.final_url,
        headers: res.headers.unwrap_or_default(),
        #[cfg(feature = "remote_addr")]
        remote_addr: res.remote_addr,
        #[cfg(feature = "cookies")]
        response_cookies: res.cookies,
        // A longer declared length is how an engine reports a cut body.
        declared_content_length: res.content_truncated.then_some(body.len() as u64 + 1),
        body,
        served: true,
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl HttpFetchEngine for SpiderCloudEngine {
    async fn fetch(&self, req: EngineRequest<'_>) -> Result<EngineResponse, EngineError> {
        // The account was refused: no page after that can be fetched.
        if let Some(err) = self.error.load().as_deref() {
            return Err(EngineError::Status(err.status));
        }

        let proxied = if self.config.mode == SpiderCloudMode::Api {
            None
        } else {
            let res =
                crate::utils::fetch_page_html_raw_only(req.url, &self.proxied, req.only_html).await;
            // A redirect has no body, which is not a sign of a block.
            if !proxy_may_refuse(req.url, res.status_code)
                && (res.status_code.is_redirection()
                    || res.status_code == StatusCode::NO_CONTENT
                    || !self
                        .config
                        .should_fallback(res.status_code.as_u16(), res.content.as_deref()))
            {
                return Ok(into_engine_response(res));
            }
            log::info!(
                "{} was blocked ({}), using the API",
                req.url,
                res.status_code
            );
            Some(res)
        };

        match (self.fetch_api(req.url).await, proxied) {
            (Ok(res), _) => Ok(into_engine_response(res)),
            // Keep what the proxy returned: it is the site's own answer.
            (Err(_), Some(res)) => Ok(into_engine_response(res)),
            (Err(err), None) if err.status == 0 => Err(EngineError::Other(err.message)),
            (Err(err), None) => Err(EngineError::Status(err.status)),
        }
    }

    async fn finish_page(&self, page: &mut Page) {
        let formats = match self.config.return_formats.as_deref() {
            Some(formats) if formats.len() > 1 => formats,
            _ => std::slice::from_ref(&self.config.return_format),
        };
        if formats == [SpiderCloudReturnFormat::Raw] || page.is_empty() {
            return;
        }

        let bytes = page.get_html_bytes_u8();
        if page.is_xml || crate::utils::is_binary_body(bytes) || !is_html(page, bytes) {
            return;
        }

        let html = page.get_html();
        let mut map = hashbrown::HashMap::with_capacity(formats.len());
        for format in formats {
            let content = convert(&html, format).await;
            map.insert(format.as_str().to_string(), bytes::Bytes::from(content));
        }

        if let Some(primary) = map.get(self.config.return_format.as_str()) {
            page.set_html_bytes(Some(primary.to_vec()));
        }
        if formats.len() > 1 {
            page.content_map = Some(map);
        }
    }
}

/// Whether the page is HTML. JSON, CSS and plain text stay as they are.
fn is_html(page: &Page, bytes: &[u8]) -> bool {
    match page
        .headers
        .as_ref()
        .and_then(|h| h.get(reqwest::header::CONTENT_TYPE))
        .and_then(|v| v.to_str().ok())
    {
        Some(content_type) => content_type.to_ascii_lowercase().contains("html"),
        // An API page has no headers.
        None => bytes
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(bytes)
            .trim_ascii_start()
            .starts_with(b"<"),
    }
}

/// Convert HTML to a return format.
async fn convert(html: &str, format: &SpiderCloudReturnFormat) -> String {
    match format {
        SpiderCloudReturnFormat::Markdown => html2md::rewrite_html_streaming(html, false).await,
        SpiderCloudReturnFormat::CommonMark => html2md::rewrite_html_streaming(html, true).await,
        SpiderCloudReturnFormat::Text => html_to_text(html),
        SpiderCloudReturnFormat::Raw | SpiderCloudReturnFormat::Bytes => html.to_string(),
    }
}

/// Elements whose text is not part of the page.
const HIDDEN: [&str; 7] = [
    "head", "script", "style", "noscript", "template", "svg", "iframe",
];

/// Elements that sit inside a line of text.
const INLINE: [&str; 21] = [
    "a", "abbr", "b", "bdi", "bdo", "cite", "code", "em", "font", "i", "kbd", "mark", "q", "s",
    "small", "span", "strong", "sub", "sup", "time", "u",
];

/// The readable text of a page, one line per block element.
fn html_to_text(html: &str) -> String {
    use lol_html::html_content::ContentType;
    use lol_html::{doc_comments, doctype, element, rewrite_str, RewriteStrSettings};

    let stripped = rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![element!("*", |el| {
                let name = el.tag_name();
                if HIDDEN.contains(&name.as_str()) {
                    el.remove();
                } else {
                    if !INLINE.contains(&name.as_str()) {
                        el.before("\n", ContentType::Text);
                        el.after("\n", ContentType::Text);
                    }
                    el.remove_and_keep_content();
                }
                Ok(())
            })],
            document_content_handlers: vec![
                doctype!(|d| {
                    d.remove();
                    Ok(())
                }),
                doc_comments!(|c| {
                    c.remove();
                    Ok(())
                }),
            ],
            // Unusual markup must not fail the whole page.
            strict: false,
            ..RewriteStrSettings::new()
        },
    )
    .unwrap_or_else(|_| html.to_string());

    let mut text = String::with_capacity(stripped.len());
    for line in stripped.lines() {
        let mut words = line.split_whitespace().peekable();
        if words.peek().is_none() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        for (i, word) in words.enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push_str(word);
        }
    }

    decode_entities(&text)
}

/// Decode numeric references and the named ones common in page text.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];

        // The longest reference handled here is well under 12 bytes.
        let end = rest.bytes().take(12).position(|b| b == b';');
        let decoded = end.and_then(|end| {
            let name = &rest[1..end];
            let ch = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "copy" => '\u{a9}',
                "reg" => '\u{ae}',
                "hellip" => '\u{2026}',
                "ndash" => '\u{2013}',
                "mdash" => '\u{2014}',
                "lsquo" => '\u{2018}',
                "rsquo" => '\u{2019}',
                "ldquo" => '\u{201c}',
                "rdquo" => '\u{201d}',
                _ => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((ch, end))
        });

        match decoded {
            Some((ch, end)) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }

    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_keeps_words_and_drops_code() {
        let text = html_to_text(
            "<!DOCTYPE html><html><head><title>t</title><style>a{}</style></head><body>\
             <!-- note --><h1>Hello   <b>there</b></h1><script>if (a < b) {}</script>\
             <p>Fish &amp; chips&nbsp;&#8212; &#x41;</p></body></html>",
        );
        assert_eq!(text, "Hello there\nFish & chips \u{2014} A");
    }

    #[test]
    fn text_survives_ambiguous_markup() {
        let text =
            html_to_text("<p>Before</p><select><xmp><script>x</script></xmp></select><p>After</p>");
        assert!(text.contains("Before"), "{text:?}");
    }

    #[test]
    fn a_cut_body_is_reported() {
        let res = |content_truncated| PageResponse {
            content: Some(b"part".to_vec()),
            content_truncated,
            ..Default::default()
        };
        assert_eq!(
            into_engine_response(res(true)).declared_content_length,
            Some(5)
        );
        assert_eq!(
            into_engine_response(res(false)).declared_content_length,
            None
        );
    }

    #[test]
    fn entities_that_are_not_references_stay() {
        assert_eq!(decode_entities("a & b &bogus; é&"), "a & b &bogus; é&");
        assert_eq!(decode_entities("&#xD800;"), "&#xD800;");
        assert_eq!(decode_entities("&ééééééé;"), "&ééééééé;");
    }

    #[test]
    fn error_text_comes_from_the_body() {
        let err = SpiderCloudError::from_body(401, br#"{"error":"bad key"}"#);
        assert!(err.is_account_error());
        assert_eq!(err.to_string(), "Spider Cloud refused the API key: bad key");

        let err = SpiderCloudError::from_body(500, b"oops");
        assert!(!err.is_account_error());
        assert_eq!(err.to_string(), "Spider Cloud answered 500: oops");
    }
}
