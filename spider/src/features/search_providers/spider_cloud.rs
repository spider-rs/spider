//! Spider Cloud search provider.
//!
//! Uses the Spider Cloud `/search` endpoint with `fetch_page_content` off, so a
//! call returns ranked links with titles and descriptions.

use super::{SearchError, SearchOptions, SearchProvider, SearchResult, SearchResults};
use crate::features::search::TimeRange;
use serde::Deserialize;
use std::time::Duration;

/// Default Spider Cloud search endpoint.
const DEFAULT_API_URL: &str = "https://api.spider.cloud/search";
/// Largest response body read before the call fails.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Request deadline.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest result count sent upstream.
const MAX_RESULTS: usize = 100;

/// Spider Cloud search provider.
///
/// Read the key from `SPIDER_CLOUD_API_KEY` and pass it to [`Self::new`].
///
/// # Example
/// ```ignore
/// use spider::features::search_providers::{SearchOptions, SearchProvider, SpiderCloudProvider};
///
/// let provider = SpiderCloudProvider::new(std::env::var("SPIDER_CLOUD_API_KEY")?);
/// let results = provider.search("rust web crawler", &SearchOptions::default(), None).await?;
/// ```
#[derive(Clone)]
pub struct SpiderCloudProvider {
    api_key: String,
    api_url: Option<String>,
}

impl std::fmt::Debug for SpiderCloudProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpiderCloudProvider")
            .field("api_url", &self.endpoint())
            .finish_non_exhaustive()
    }
}

impl SpiderCloudProvider {
    /// Create a provider with a Spider Cloud API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            api_url: None,
        }
    }

    /// Use another endpoint. The API key is sent to this URL.
    pub fn with_api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    fn endpoint(&self) -> &str {
        self.api_url.as_deref().unwrap_or(DEFAULT_API_URL)
    }

    /// Build the request body for a query and its options.
    fn request_body(
        query: &str,
        options: &SearchOptions,
    ) -> Result<serde_json::Value, SearchError> {
        let mut search = query.trim().to_string();

        if let Some(sites) = options.site_filter.as_deref() {
            let sites: Vec<String> = sites
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| format!("site:{s}"))
                .collect();
            if !sites.is_empty() {
                search.push(' ');
                if sites.len() == 1 {
                    search.push_str(&sites[0]);
                } else {
                    search.push('(');
                    search.push_str(&sites.join(" OR "));
                    search.push(')');
                }
            }
        }
        if let Some(exclude) = options.exclude_domains.as_deref() {
            for domain in exclude.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                search.push_str(" -site:");
                search.push_str(domain);
            }
        }

        let mut body = serde_json::json!({
            "search": search,
            "fetch_page_content": false,
        });

        if let Some(limit) = options.limit {
            body["num"] = serde_json::json!(limit.clamp(1, MAX_RESULTS));
        }
        if let Some(country) = options.country.as_deref() {
            body["country"] = serde_json::json!(country.to_ascii_lowercase());
        }
        if let Some(language) = options.language.as_deref() {
            body["language"] = serde_json::json!(language.to_ascii_lowercase());
        }
        if let Some(range) = &options.time_range {
            body["tbs"] = serde_json::json!(match range {
                TimeRange::Day => "qdr:d",
                TimeRange::Week => "qdr:w",
                TimeRange::Month => "qdr:m",
                TimeRange::Year => "qdr:y",
                TimeRange::Custom { .. } => {
                    return Err(SearchError::InvalidQuery(
                        "Spider Cloud search does not support custom date ranges".into(),
                    ));
                }
            });
        }

        Ok(body)
    }
}

impl SearchProvider for SpiderCloudProvider {
    async fn search(
        &self,
        query: &str,
        options: &SearchOptions,
        client: Option<&reqwest::Client>,
    ) -> Result<SearchResults, SearchError> {
        if !self.is_configured() {
            return Err(SearchError::AuthenticationFailed);
        }
        if query.trim().is_empty() {
            return Err(SearchError::InvalidQuery("query is empty".into()));
        }
        let body = Self::request_body(query, options)?;

        let owned_client;
        let client = match client {
            Some(c) => c,
            None => {
                owned_client = reqwest::ClientBuilder::new()
                    .timeout(REQUEST_TIMEOUT)
                    .build()
                    .map_err(|e| SearchError::RequestFailed(e.to_string()))?;
                &owned_client
            }
        };

        let mut response = client
            .post(self.endpoint())
            .bearer_auth(&self.api_key)
            .header("Content-Type", "application/json")
            .timeout(REQUEST_TIMEOUT)
            .json(&body)
            .send()
            .await
            .map_err(|_| {
                SearchError::RequestFailed("Spider Cloud request failed or timed out".into())
            })?;

        let status = response.status().as_u16();
        match status {
            // A confirmed empty answers 404 with an empty `content` list.
            200 | 404 => {}
            401 | 403 => return Err(SearchError::AuthenticationFailed),
            402 => {
                return Err(SearchError::ProviderError(
                    "Spider Cloud credits exhausted; check your account balance".into(),
                ))
            }
            429 => return Err(SearchError::RateLimited),
            other => {
                return Err(SearchError::ProviderError(format!(
                    "HTTP {other} from Spider Cloud"
                )))
            }
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            SearchError::RequestFailed("Spider Cloud response could not be read".into())
        })? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(SearchError::ProviderError(
                    "Spider Cloud response exceeded 2 MiB".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        let data: Response = serde_json::from_slice(&bytes).map_err(|_| {
            SearchError::ProviderError("Spider Cloud returned a malformed response".into())
        })?;

        if status == 404 && !data.content.is_empty() {
            return Err(SearchError::ProviderError(
                "HTTP 404 from Spider Cloud".into(),
            ));
        }
        if data.degraded && data.content.is_empty() {
            return Err(SearchError::ProviderError(
                "Spider Cloud search failed upstream; retry later".into(),
            ));
        }

        let limit = options.limit.unwrap_or(usize::MAX);
        let mut results = SearchResults::new(query);
        for row in data.content {
            if results.len() >= limit {
                break;
            }
            if row.url.is_empty() {
                continue;
            }
            let mut result = SearchResult::new(row.title, row.url, results.len() + 1);
            if let Some(description) = row.description.filter(|d| !d.trim().is_empty()) {
                result = result.with_snippet(description);
            }
            results.push(result);
        }

        Ok(results)
    }

    fn provider_name(&self) -> &'static str {
        "spider_cloud"
    }
}

impl SpiderCloudProvider {
    /// Whether an API key is set.
    pub fn is_configured(&self) -> bool {
        !self.api_key.trim().is_empty()
    }
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    content: Vec<Row>,
    #[serde(default)]
    degraded: bool,
}

#[derive(Deserialize)]
struct Row {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_endpoint() {
        let provider = SpiderCloudProvider::new("k");
        assert_eq!(provider.endpoint(), DEFAULT_API_URL);
        assert_eq!(provider.provider_name(), "spider_cloud");
        assert!(provider.is_configured());
        assert!(!SpiderCloudProvider::new(" ").is_configured());
    }

    #[test]
    fn custom_endpoint() {
        let provider = SpiderCloudProvider::new("k").with_api_url("http://127.0.0.1:1/search");
        assert_eq!(provider.endpoint(), "http://127.0.0.1:1/search");
    }

    #[test]
    fn debug_hides_key() {
        let debug = format!("{:?}", SpiderCloudProvider::new("secret-key-123"));
        assert!(!debug.contains("secret-key-123"));
    }

    #[test]
    fn body_maps_options() {
        let options = SearchOptions::new()
            .with_limit(250)
            .with_country("US")
            .with_language("EN")
            .with_site_filter(vec!["rust-lang.org".into(), "docs.rs".into()])
            .with_exclude_domains(vec!["example.com".into()])
            .with_time_range(TimeRange::Week);
        let body = SpiderCloudProvider::request_body(" rust crawler ", &options).unwrap();
        assert_eq!(
            body["search"],
            "rust crawler (site:rust-lang.org OR site:docs.rs) -site:example.com"
        );
        assert_eq!(body["num"], 100);
        assert_eq!(body["country"], "us");
        assert_eq!(body["language"], "en");
        assert_eq!(body["tbs"], "qdr:w");
        assert_eq!(body["fetch_page_content"], false);
    }

    #[test]
    fn body_defaults_are_minimal() {
        let body = SpiderCloudProvider::request_body("q", &SearchOptions::default()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"search": "q", "fetch_page_content": false})
        );
    }

    #[test]
    fn custom_range_is_rejected() {
        let options = SearchOptions::new().with_time_range(TimeRange::Custom {
            start: "2026-01-01".into(),
            end: "2026-02-01".into(),
        });
        assert!(matches!(
            SpiderCloudProvider::request_body("q", &options),
            Err(SearchError::InvalidQuery(_))
        ));
    }
}
