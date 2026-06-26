//! Web search: the only path by which the model may claim current information. Per the
//! design spec, results carry title, URL, publication date (when available), snippet,
//! provider, and retrieval time; providers are tried in order (Tavily primary, then a
//! configurable fallback such as Exa or the local websearch-api); and the query is an
//! outbound payload, so it passes the content-level egress scan before being sent. When
//! every provider fails or returns nothing, the search errors rather than fabricating
//! freshness, so the agent asks for an alternative source.

use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::dispatch::ToolExecutor;
use crate::egress_guard::{EgressDecision, screen};

/// One search hit with the metadata the spec requires for citations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub published: Option<String>,
    pub snippet: String,
    pub provider: String,
    pub retrieved_at: String,
}

pub type SearchFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<SearchResult>>> + Send + 'a>>;

/// A single search backend.
pub trait SearchProvider: Send + Sync {
    fn name(&self) -> &str;
    fn search<'a>(&'a self, query: &'a str) -> SearchFuture<'a>;
}

/// Orchestrates providers with ordered fallback and outbound query screening.
pub struct WebSearch {
    providers: Vec<Box<dyn SearchProvider>>,
}

impl WebSearch {
    pub fn new(providers: Vec<Box<dyn SearchProvider>>) -> Self {
        Self { providers }
    }

    pub async fn search(&self, query: &str) -> Result<Vec<SearchResult>> {
        // The query leaves the machine, so screen it for secrets first.
        if let EgressDecision::Block { findings } = screen(&Value::String(query.to_owned())) {
            let kinds: Vec<&str> = findings.iter().map(|f| f.kind.as_str()).collect();
            bail!(
                "search query blocked: possible secrets [{}]",
                kinds.join(", ")
            );
        }
        if self.providers.is_empty() {
            bail!("no search providers configured");
        }

        let mut last_error = None;
        for provider in &self.providers {
            match provider.search(query).await {
                Ok(results) if !results.is_empty() => return Ok(results),
                Ok(_) => last_error = Some(format!("{} returned no results", provider.name())),
                Err(error) => last_error = Some(format!("{} failed: {error}", provider.name())),
            }
        }
        Err(anyhow!(
            "no search results: {}",
            last_error.unwrap_or_else(|| "all providers exhausted".into())
        ))
    }
}

/// Render results as numbered citations with source links, for grounded responses.
pub fn format_citations(results: &[SearchResult]) -> String {
    results
        .iter()
        .enumerate()
        .map(|(index, result)| {
            let date = result
                .published
                .as_deref()
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            format!("[{}] {} — {}{}", index + 1, result.title, result.url, date)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn now_unix() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// Parse a Tavily-shaped response into results.
pub fn parse_tavily(value: &Value, retrieved_at: &str) -> Vec<SearchResult> {
    value
        .get("results")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| SearchResult {
                    title: string_field(item, "title"),
                    url: string_field(item, "url"),
                    published: item
                        .get("published_date")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    snippet: string_field(item, "content"),
                    provider: "tavily".into(),
                    retrieved_at: retrieved_at.to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_field(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A `ToolExecutor` exposing `web.search`. Network egress defaults to allow, so the
/// policy gate runs this without an approval dialog; the egress scan still applies.
pub struct SearchExecutor {
    search: WebSearch,
}

impl SearchExecutor {
    pub fn new(search: WebSearch) -> Self {
        Self { search }
    }
}

impl ToolExecutor for SearchExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl Future<Output = Result<Value, String>> + Send {
        let known = tool == "web" && action == "search";
        let query = parameters
            .get("query")
            .and_then(Value::as_str)
            .map(str::to_owned);
        async move {
            if !known {
                return Err(format!("unsupported tool action {tool}.{action}"));
            }
            let query = query.ok_or("missing string parameter \"query\"")?;
            let results = self
                .search
                .search(&query)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "results": results,
                "citations": format_citations(&results),
            }))
        }
    }
}

/// Tavily HTTP provider. Parser is unit-tested; the network call is not.
pub struct TavilyProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: secret_store::SecretString,
}

impl TavilyProvider {
    pub fn new(api_key: secret_store::SecretString) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint: "https://api.tavily.com/search".into(),
            api_key,
        }
    }
}

impl SearchProvider for TavilyProvider {
    fn name(&self) -> &str {
        "tavily"
    }

    fn search<'a>(&'a self, query: &'a str) -> SearchFuture<'a> {
        Box::pin(async move {
            let response = self
                .client
                .post(&self.endpoint)
                .json(&json!({ "api_key": self.api_key.expose(), "query": query }))
                .send()
                .await?;
            if !response.status().is_success() {
                bail!("tavily returned HTTP {}", response.status());
            }
            let body = response.json::<Value>().await?;
            Ok(parse_tavily(&body, &now_unix()))
        })
    }
}

/// Parse a SearXNG `/search?format=json` response into results.
pub fn parse_searxng(value: &Value, retrieved_at: &str) -> Vec<SearchResult> {
    value
        .get("results")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| SearchResult {
                    title: string_field(item, "title"),
                    url: string_field(item, "url"),
                    published: item
                        .get("publishedDate")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    snippet: string_field(item, "content"),
                    provider: "searxng".into(),
                    retrieved_at: retrieved_at.to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Self-hosted SearXNG provider — keyless, points at a local instance's JSON API
/// (`{base}/search?q=...&format=json`). The instance is local, so the request bypasses
/// the system proxy. Parser is unit-tested; the network call is not.
pub struct SearxngProvider {
    client: reqwest::Client,
    base_url: String,
    /// Comma-separated engine list (e.g. "bing,brave,duckduckgo"); `None` = instance default.
    /// Pinning engines avoids CAPTCHA-prone ones returning nothing on a flagged proxy IP.
    engines: Option<String>,
}

impl SearxngProvider {
    pub fn new(base_url: impl Into<String>, engines: Option<String>) -> Self {
        Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("searxng client builds"),
            base_url: base_url.into(),
            engines,
        }
    }
}

impl SearchProvider for SearxngProvider {
    fn name(&self) -> &str {
        "searxng"
    }

    fn search<'a>(&'a self, query: &'a str) -> SearchFuture<'a> {
        Box::pin(async move {
            let url = format!("{}/search", self.base_url.trim_end_matches('/'));
            let mut params: Vec<(&str, &str)> = vec![("q", query), ("format", "json")];
            if let Some(engines) = &self.engines {
                params.push(("engines", engines));
            }
            let response = self
                .client
                .get(&url)
                .query(&params)
                .header("Accept", "application/json")
                .send()
                .await?;
            if !response.status().is_success() {
                bail!("searxng returned HTTP {}", response.status());
            }
            let body = response.json::<Value>().await?;
            Ok(parse_searxng(&body, &now_unix()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider {
        name: &'static str,
        results: Vec<SearchResult>,
        fail: bool,
    }

    impl SearchProvider for FakeProvider {
        fn name(&self) -> &str {
            self.name
        }
        fn search<'a>(&'a self, _query: &'a str) -> SearchFuture<'a> {
            let fail = self.fail;
            let results = self.results.clone();
            Box::pin(async move {
                if fail {
                    bail!("provider down")
                } else {
                    Ok(results)
                }
            })
        }
    }

    fn result(title: &str) -> SearchResult {
        SearchResult {
            title: title.into(),
            url: format!("https://example.test/{title}"),
            published: Some("2026-06-01".into()),
            snippet: "snippet".into(),
            provider: "fake".into(),
            retrieved_at: "0".into(),
        }
    }

    #[test]
    fn parses_tavily_results() {
        let body = json!({
            "results": [
                {"title": "Rust 2024", "url": "https://r.test", "content": "edition", "published_date": "2026-01-01"},
                {"title": "No date", "url": "https://n.test", "content": "x"}
            ]
        });
        let parsed = parse_tavily(&body, "123");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].published.as_deref(), Some("2026-01-01"));
        assert_eq!(parsed[1].published, None);
        assert_eq!(parsed[0].provider, "tavily");
        assert_eq!(parsed[0].retrieved_at, "123");
    }

    #[test]
    fn parses_searxng_results() {
        let body = json!({
            "results": [
                {"title": "Claude", "url": "https://claude.com", "content": "AI by Anthropic", "publishedDate": "2026-06-01"},
                {"title": "No date", "url": "https://n.test", "content": "x"}
            ]
        });
        let parsed = parse_searxng(&body, "123");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].published.as_deref(), Some("2026-06-01"));
        assert_eq!(parsed[1].published, None);
        assert_eq!(parsed[0].provider, "searxng");
        assert_eq!(parsed[0].snippet, "AI by Anthropic");
    }

    #[test]
    fn citations_number_results_with_links_and_dates() {
        let citations = format_citations(&[result("A"), result("B")]);
        assert!(citations.contains("[1] A — https://example.test/A (2026-06-01)"));
        assert!(citations.contains("[2] B — https://example.test/B"));
    }

    #[tokio::test]
    async fn falls_back_to_the_next_provider() {
        let search = WebSearch::new(vec![
            Box::new(FakeProvider {
                name: "primary",
                results: vec![],
                fail: true,
            }),
            Box::new(FakeProvider {
                name: "secondary",
                results: vec![result("hit")],
                fail: false,
            }),
        ]);
        let results = search.search("rust release").await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "hit");
    }

    #[tokio::test]
    async fn empty_results_error_rather_than_fabricate() {
        let search = WebSearch::new(vec![Box::new(FakeProvider {
            name: "primary",
            results: vec![],
            fail: false,
        })]);
        assert!(search.search("obscure query").await.is_err());
    }

    #[tokio::test]
    async fn a_query_carrying_a_secret_is_blocked() {
        let search = WebSearch::new(vec![Box::new(FakeProvider {
            name: "primary",
            results: vec![result("x")],
            fail: false,
        })]);
        let result = search.search("leak AKIAIOSFODNN7EXAMPLE please").await;
        assert!(result.is_err());
    }
}
