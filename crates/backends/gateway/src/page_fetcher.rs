//! The pages that web-search results cite, fetched over HTTPS, all of one
//! search at the same time, and turned into markdown ([`crate::markdown`]).
//!
//! A result's URL comes from the web, so the client fetches only `https`
//! URLs, also after a redirect, and sends no credential or cookie. The metadata
//! service of an instance and a host that a name was pointed at have no valid
//! certificate for that name, so the TLS handshake refuses them. The client
//! does not check each address, because that check takes more code than the
//! fetch.

use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{Response, redirect};
use stash_backend::{BackendError, Result};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use url::Url;

use crate::markdown;

/// How long a fetch waits, and how much of a page it keeps.
#[derive(Clone, Copy, Debug)]
struct FetchConfiguration {
    connect_timeout: Duration,
    /// One page, from the request to the last byte.
    request_timeout: Duration,
    /// The pages of one [`PageFetcher::fetch_all`] arrive within this time,
    /// or the late ones are left out.
    fetch_all_timeout: Duration,
    max_redirects: usize,
    /// The most bytes of a page that are read. The rest is not downloaded.
    max_download_bytes: usize,
    /// The most bytes of markdown that a page gives to its file.
    max_markdown_bytes: usize,
}

impl Default for FetchConfiguration {
    fn default() -> Self {
        FetchConfiguration {
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(8),
            fetch_all_timeout: Duration::from_secs(10),
            max_redirects: 5,
            max_download_bytes: 4 * 1024 * 1024,
            max_markdown_bytes: 256 * 1024,
        }
    }
}

/// The media types that are turned into markdown.
const HTML_CONTENT_TYPES: [&str; 2] = ["text/html", "application/xhtml+xml"];
/// The media types that are kept as they are. Any other type, such as a PDF,
/// is not a page.
const TEXT_CONTENT_TYPES: [&str; 2] = ["text/markdown", "text/plain"];
const ACCEPT_HEADER: &str = "text/html, application/xhtml+xml, text/markdown, text/plain;q=0.9";
const USER_AGENT: &str = concat!("stash/", env!("CARGO_PKG_VERSION"));

/// Fetches pages as markdown. A clone shares the connection pool.
#[derive(Clone)]
pub(crate) struct PageFetcher {
    http: reqwest::Client,
    config: FetchConfiguration,
}

impl PageFetcher {
    pub(crate) fn new() -> Result<Self> {
        PageFetcher::build(FetchConfiguration::default(), true)
    }

    /// A fetcher that also takes `http` URLs, so a test can serve pages.
    #[cfg(test)]
    pub(crate) fn over_http() -> Self {
        PageFetcher::build(FetchConfiguration::default(), false).unwrap()
    }

    fn build(config: FetchConfiguration, https_only: bool) -> Result<Self> {
        let http = reqwest::Client::builder()
            .https_only(https_only)
            .redirect(redirect::Policy::limited(config.max_redirects))
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|error| {
                BackendError::other().with_code(format!("the page client: {error}"))
            })?;
        Ok(PageFetcher { http, config })
    }

    /// The markdown of each page of `urls`, in the same order. The pages are
    /// fetched at the same time. A page that fails, is late, or is not HTML or
    /// text is `None`.
    pub(crate) async fn fetch_all(&self, urls: Vec<String>) -> Vec<Option<String>> {
        let wait = self.config.fetch_all_timeout;
        let deadline = Instant::now() + wait;
        let mut pages = vec![None; urls.len()];
        let mut fetches = JoinSet::new();
        for (index, url) in urls.into_iter().enumerate() {
            let fetcher = self.clone();
            fetches.spawn(async move {
                let page = timeout_at(deadline, fetcher.page(&url)).await;
                (index, url, page)
            });
        }
        while let Some(fetched) = fetches.join_next().await {
            let Ok((index, url, page)) = fetched else {
                continue;
            };
            match page {
                Ok(Ok(page)) => {
                    if let Some(slot) = pages.get_mut(index) {
                        *slot = Some(page);
                    }
                }
                Ok(Err(why)) => tracing::debug!("page {url} not fetched: {why}"),
                Err(_) => tracing::debug!("page {url} not fetched in {wait:?}"),
            }
        }
        pages
    }

    /// The page at `url` as markdown.
    async fn page(&self, url: &str) -> Result<String> {
        let mut response = self
            .http
            .get(url)
            .header(ACCEPT, ACCEPT_HEADER)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(BackendError::from_status(response.status().as_u16(), ""));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_html = HTML_CONTENT_TYPES
            .iter()
            .any(|kind| content_type.starts_with(kind));
        if !is_html
            && !TEXT_CONTENT_TYPES
                .iter()
                .any(|kind| content_type.starts_with(kind))
        {
            return Err(BackendError::unsupported().with_code("the page is not HTML or text"));
        }
        // Links in the page are relative to where it ends, after redirects.
        // A link on that origin is a path only when the cited URL, which the
        // file shows, has the same origin.
        let base = response.url().clone();
        let paths_on = Url::parse(url)
            .is_ok_and(|cited| cited.origin() == base.origin())
            .then(|| base.origin());
        let (body, cut_short) = read_capped(&mut response, self.config.max_download_bytes).await?;
        // shortcut: each page is read as UTF-8; decode its charset when a
        // non-UTF-8 page shows as noise.
        let text = String::from_utf8(body)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        let markdown = if is_html {
            tokio::task::spawn_blocking(move || {
                markdown::from_html(&text, &base, paths_on.as_ref())
            })
            .await
            .map_err(|error| BackendError::other().with_code(error.to_string()))?
            .map_err(BackendError::malformed)?
        } else {
            text
        };
        let markdown = markdown.trim();
        if markdown.is_empty() {
            return Err(BackendError::malformed("the page has no text"));
        }
        Ok(markdown::capped(
            markdown,
            self.config.max_markdown_bytes,
            cut_short,
        ))
    }
}

/// At most `max_bytes` of the body, and whether the body was longer.
async fn read_capped(response: &mut Response, max_bytes: usize) -> Result<(Vec<u8>, bool)> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = max_bytes.saturating_sub(body.len());
        if chunk.len() > room {
            body.extend_from_slice(chunk.get(..room).unwrap_or_default());
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use stash_backend::stub::{StubEndpoint, StubResponse};

    fn html(body: &str) -> StubResponse {
        page(200, "text/html; charset=utf-8", body)
    }

    fn page(status: u16, content_type: &str, body: &str) -> StubResponse {
        StubResponse {
            content_type: content_type.into(),
            ..StubResponse::status(status, body)
        }
    }

    async fn fetch_one(fetcher: &PageFetcher, url: &str) -> Option<String> {
        fetcher
            .fetch_all(vec![url.to_owned()])
            .await
            .pop()
            .flatten()
    }

    #[tokio::test]
    async fn a_plain_http_page_is_not_fetched() {
        let stub = StubEndpoint::serving(vec![html("<p>secret</p>")]).await;

        let refused = PageFetcher::new()
            .unwrap()
            .page(stub.base_url())
            .await
            .unwrap_err()
            .to_string();

        assert!(refused.contains("URL scheme is not allowed"), "{refused}");
        assert!(stub.requests().is_empty(), "the stub got a request");
    }

    #[tokio::test]
    async fn an_html_page_comes_back_as_markdown_with_links_on_its_origin_as_paths() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(302, "").with_header("location", "/moved/here"),
            html("<nav>Menu</nav><h1>Notes</h1><p><a href='next'>Next</a></p>"),
        ])
        .await;

        let page = fetch_one(&PageFetcher::over_http(), stub.base_url()).await;

        assert_eq!(page.as_deref(), Some("# Notes\n\n[Next](/moved/next)"));
    }

    #[tokio::test]
    async fn a_page_redirected_to_another_origin_keeps_its_links_absolute() {
        let target = StubEndpoint::serving(vec![html("<p><a href='/next'>Next</a></p>")]).await;
        let cited = StubEndpoint::serving(vec![
            StubResponse::status(302, "").with_header("location", target.base_url()),
        ])
        .await;

        let page = fetch_one(&PageFetcher::over_http(), cited.base_url()).await;

        let next = Url::parse(target.base_url())
            .unwrap()
            .join("/next")
            .unwrap();
        assert_eq!(page, Some(format!("[Next]({next})")));
    }

    #[tokio::test]
    async fn a_page_request_carries_no_credential_and_names_stash() {
        let stub = StubEndpoint::serving(vec![html("<p>ok</p>")]).await;

        fetch_one(&PageFetcher::over_http(), stub.base_url()).await;

        let request = stub.requests().pop().unwrap();
        assert_eq!(request.header("authorization"), None);
        assert_eq!(request.header("cookie"), None);
        assert!(request.header("user-agent").unwrap().starts_with("stash/"));
    }

    #[tokio::test]
    async fn plain_text_is_kept_and_a_pdf_or_an_error_page_gives_nothing() {
        let text = StubEndpoint::serving(vec![page(200, "text/plain", "  just text\n")]).await;
        let pdf = StubEndpoint::serving(vec![page(200, "application/pdf", "%PDF-1.7")]).await;
        let missing = StubEndpoint::serving(vec![page(404, "text/html", "<p>gone</p>")]).await;
        let fetcher = PageFetcher::over_http();

        assert_eq!(
            fetch_one(&fetcher, text.base_url()).await.as_deref(),
            Some("just text")
        );
        assert_eq!(fetch_one(&fetcher, pdf.base_url()).await, None);
        assert_eq!(fetch_one(&fetcher, missing.base_url()).await, None);
    }

    #[tokio::test]
    async fn a_page_cut_by_the_download_limit_says_that_it_is_truncated() {
        let stub = StubEndpoint::serving(vec![page(200, "text/plain", "abcdefgh")]).await;
        let config = FetchConfiguration {
            max_download_bytes: 4,
            ..FetchConfiguration::default()
        };
        let fetcher = PageFetcher::build(config, false).unwrap();

        let fetched = fetch_one(&fetcher, stub.base_url()).await;

        assert_eq!(fetched.as_deref(), Some("abcd\n\n[Page truncated]"));
    }

    #[tokio::test]
    async fn a_page_that_comes_after_the_fetch_all_timeout_is_left_out() {
        let late =
            StubEndpoint::serving(vec![html("<p>late</p>").with_delay(Duration::from_secs(5))])
                .await;
        let on_time = StubEndpoint::serving(vec![html("<p>on time</p>")]).await;
        let config = FetchConfiguration {
            fetch_all_timeout: Duration::from_millis(300),
            ..FetchConfiguration::default()
        };
        let fetcher = PageFetcher::build(config, false).unwrap();

        let pages = tokio::time::timeout(
            Duration::from_secs(2),
            fetcher.fetch_all(vec![
                late.base_url().to_owned(),
                on_time.base_url().to_owned(),
            ]),
        )
        .await
        .expect("fetch_all returns at its timeout");

        assert_eq!(pages, [None, Some("on time".to_owned())]);
    }

    #[tokio::test]
    async fn a_page_that_redirects_more_than_the_limit_is_not_fetched() {
        let looping = StubEndpoint::serving(vec![
            StubResponse::status(302, "").with_header("location", "/again"),
        ])
        .await;
        let config = FetchConfiguration {
            max_redirects: 2,
            ..FetchConfiguration::default()
        };
        let fetcher = PageFetcher::build(config, false).unwrap();

        let refused = fetcher
            .page(looping.base_url())
            .await
            .unwrap_err()
            .to_string();

        assert!(refused.contains("too many redirects"), "{refused}");
        assert_eq!(
            looping.requests().len(),
            3,
            "the first request and 2 redirects"
        );
    }

    #[tokio::test]
    async fn the_pages_come_back_in_the_order_of_their_urls() {
        let slow = StubEndpoint::serving(vec![
            html("<p>slow</p>").with_delay(Duration::from_millis(200)),
        ])
        .await;
        let fast = StubEndpoint::serving(vec![html("<p>fast</p>")]).await;

        let pages = PageFetcher::over_http()
            .fetch_all(vec![slow.base_url().to_owned(), fast.base_url().to_owned()])
            .await;

        assert_eq!(pages, [Some("slow".to_owned()), Some("fast".to_owned())]);
    }
}
