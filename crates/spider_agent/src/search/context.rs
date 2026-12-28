//! Optional Context.dev search with query-relevant Highlights.

use super::{SearchError, SearchProvider, SearchResult, SearchResults};
use crate::config::{SearchOptions, TimeRange};
use async_trait::async_trait;
use serde::Deserialize;
use std::time::Duration;

const API_URL: &str = "https://api.context.dev/v1/web/search";
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Context.dev search provider. Requests use API credits and enable Highlights.
///
/// Read the key from `CONTEXT_DEV_API_KEY` and pass it to [`Self::new`].
#[derive(Clone)]
pub struct ContextProvider {
    api_key: String,
    api_url: Option<String>,
}

impl std::fmt::Debug for ContextProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextProvider").finish_non_exhaustive()
    }
}

impl ContextProvider {
    /// Create a provider with a Context.dev API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            api_url: None,
        }
    }

    /// Use a trusted alternative endpoint; API credentials are sent to this URL.
    pub fn with_api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }
}

#[async_trait]
impl SearchProvider for ContextProvider {
    async fn search(
        &self,
        query: &str,
        options: &SearchOptions,
        client: &reqwest::Client,
    ) -> Result<SearchResults, SearchError> {
        if !self.is_configured() {
            return Err(SearchError::AuthenticationFailed);
        }
        if query.trim().is_empty() || query.chars().count() > 500 {
            return Err(SearchError::InvalidQuery(
                "Context queries require 1 to 500 characters".into(),
            ));
        }
        let limit = options.limit.unwrap_or(10);
        if !(1..=100).contains(&limit) {
            return Err(SearchError::InvalidQuery(
                "Context limits must be between 1 and 100".into(),
            ));
        }
        let mut body = serde_json::json!({"query":query,"numResults":limit,"highlightsOptions":{"enabled":true}});
        for (name, domains) in [
            ("includeDomains", &options.site_filter),
            ("excludeDomains", &options.exclude_domains),
        ] {
            if let Some(domains) = domains {
                if domains.len() > 100 || domains.iter().any(|s| s.trim().chars().count() < 3) {
                    return Err(SearchError::InvalidQuery("Context domain filters require at most 100 domains of at least 3 characters".into()));
                }
                body[name] = serde_json::json!(domains);
            }
        }
        if let Some(country) = &options.country {
            if country.len() != 2 || !country.bytes().all(|c| c.is_ascii_alphabetic()) {
                return Err(SearchError::InvalidQuery(
                    "Context country must be a two-letter code".into(),
                ));
            }
            body["country"] = serde_json::json!(if country.eq_ignore_ascii_case("uk") {
                "gb".to_owned()
            } else {
                country.to_ascii_lowercase()
            });
        }
        if let Some(language) = &options.language {
            if language.eq_ignore_ascii_case("all") {
                body["languages"] = serde_json::json!("all");
            } else if (2..=3).contains(&language.len())
                && language.bytes().all(|c| c.is_ascii_alphabetic())
            {
                body["languages"] = serde_json::json!([language.to_ascii_lowercase()]);
            } else {
                return Err(SearchError::InvalidQuery(
                    "Context language must be a language code or all".into(),
                ));
            }
        }
        if let Some(range) = &options.time_range {
            body["freshness"] = serde_json::json!(match range {
                TimeRange::Day => "last_24_hours",
                TimeRange::Week => "last_week",
                TimeRange::Month => "last_month",
                TimeRange::Year => "last_year",
                TimeRange::Custom { .. } =>
                    return Err(SearchError::InvalidQuery(
                        "Context does not support custom date ranges".into()
                    )),
            });
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut response = client
                .post(self.api_url.as_deref().unwrap_or(API_URL))
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
                .await
                .map_err(|_| {
                    SearchError::RequestFailed("Context request failed or timed out".into())
                })?;
            match response.status().as_u16() {
                200 => {}
                401 | 403 => return Err(SearchError::AuthenticationFailed),
                402 => {
                    return Err(SearchError::ProviderError(
                        "Context credits exhausted; check your account balance".into(),
                    ))
                }
                429 => return Err(SearchError::RateLimited),
                status => {
                    return Err(SearchError::ProviderError(format!(
                        "Context returned HTTP {status}"
                    )))
                }
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| {
                SearchError::RequestFailed("Context response could not be read".into())
            })? {
                if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(SearchError::ProviderError(
                        "Context response exceeded 2 MiB".into(),
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            let invalid = || {
                SearchError::ProviderError(
                    "Context returned malformed or partial search results".into(),
                )
            };
            let data: Response = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if data.partial {
                return Err(invalid());
            }
            let mut results = SearchResults::new(query);
            for row in data.results {
                let url = reqwest::Url::parse(&row.url).map_err(|_| invalid())?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || row
                        .url
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
                {
                    return Err(invalid());
                }
                let passages = match row.highlights {
                    Some(h) if h.code.is_empty() => return Err(invalid()),
                    Some(h) if h.code == "SUCCESS" => h
                        .highlights
                        .ok_or_else(invalid)?
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                };
                let snippet = if passages.is_empty() {
                    format!(
                        "Search description: {}",
                        row.description.unwrap_or_default()
                    )
                } else {
                    passages.join("\n")
                };
                if results.len() < limit {
                    results.push(
                        SearchResult::new(row.title, row.url, results.len() + 1)
                            .with_snippet(snippet),
                    );
                }
            }
            Ok(results)
        })
        .await
        .map_err(|_| SearchError::RequestFailed("Context request timed out".into()))?
    }

    fn provider_name(&self) -> &'static str {
        "context"
    }

    fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
            && self.api_key.bytes().all(|c| (33..=126).contains(&c))
            && !self.api_key.starts_with('<')
            && !self.api_key.eq_ignore_ascii_case("YOUR_CONTEXT_API_KEY")
            && !self.api_key.eq_ignore_ascii_case("YOUR_API_KEY")
    }
}

#[derive(Deserialize)]
struct Response {
    results: Vec<Row>,
    #[serde(default)]
    partial: bool,
}

#[derive(Deserialize)]
struct Row {
    title: String,
    url: String,
    description: Option<String>,
    highlights: Option<Highlights>,
}

#[derive(Deserialize)]
struct Highlights {
    code: String,
    highlights: Option<Vec<String>>,
}
