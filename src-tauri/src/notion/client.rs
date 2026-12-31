//! Talking to Notion, paced so the API does not push back.
//!
//! Notion allows "an average of three requests per second, with some bursts". Exceeding it
//! returns 429 with a `Retry-After` header, and the limit is **per workspace**, shared with
//! anything else the user has connected. So this client is deliberately conservative: it
//! spaces its own requests rather than sprinting until Notion complains, because the cost
//! of complaining is borne by the user's whole workspace, not just this app.
//!
//! Every call goes through [`NotionClient::request`], which is the only place that knows
//! about pacing, retries, or how a Notion error becomes one of ours. Adding an endpoint is
//! a typed method over that, not a new place to get any of it subtly different.
//!
//! ## What the errors mean, and why the distinction is load-bearing
//!
//! - [`NotionError::Unauthorized`] stops the whole run. A revoked token cannot recover by
//!   being tried again, and every retry spends the shared workspace budget on a request
//!   that is certain to fail.
//! - [`NotionError::Validation`] is one note's problem: it is recorded against that note,
//!   which is skipped and retried next run. One malformed note halting the publisher
//!   indefinitely is the failure most likely to go unnoticed for weeks.
//! - [`NotionError::RateLimited`] is only returned after retries are exhausted. The normal
//!   case is handled here and never reaches the caller.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::config::{DatabaseLink, API_VERSION, MARKER, NOTE_ID_PROPERTY};

const API_BASE: &str = "https://api.notion.com/v1";

/// Minimum gap between requests: three per second, with the interval rounded up rather
/// than down so rounding error cannot put us over the published average.
const MIN_INTERVAL: Duration = Duration::from_millis(334);

/// How many times a 429 or 529 is waited out before giving up on a note.
const MAX_RETRIES: u32 = 4;

/// How many times a failure to connect is retried before Notion counts as unreachable.
///
/// On 2026-09-30 about one fresh connection to `api.notion.com` in ten timed out while
/// connecting, for a few minutes, and each one failed the setup or publish it was part of
/// (#176). Two retries absorb that, while a machine that is really offline still learns so
/// within about two seconds of backoff.
const CONNECT_RETRIES: u32 = 2;

/// Longest a connection may take to open before it counts as a failure to connect.
///
/// Without it a stalled connect runs into the 30 s request timeout instead, and that
/// error cannot tell "never reached Notion" from "sent, and no answer yet".
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait before each look for a request whose connection was lost, to see
/// whether it landed. See `LOST_CONNECTION_LOOKUPS`.
pub(crate) const LOST_CONNECTION_SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(2)
};

/// How many times to look for a request whose connection was lost before taking it as not
/// landed. Three looks two seconds apart cover the few seconds a new page or database can take
/// to become visible to a query.
pub(crate) const LOST_CONNECTION_LOOKUPS: u32 = 3;

/// Longest we will honour a `Retry-After` before treating it as a failure.
///
/// Notion is entitled to ask for a long wait, but a background publisher blocking for
/// minutes is indistinguishable from one that has hung. Past this, the note is deferred to
/// the next poll, which is a wait the user can see the end of.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotionError {
    /// Machine-local publisher state could not be persisted safely.
    Local(String),
    /// The token was rejected. Fatal to the run.
    Unauthorized(String),
    /// Notion refused this specific request. One note's problem.
    Validation(String),
    /// Still rate limited after exhausting retries.
    RateLimited,
    /// The page or database is gone, or the integration lost access to it.
    NotFound(String),
    /// Anything else Notion returned.
    Api { status: u16, message: String },
    /// The request never completed — offline, DNS, TLS.
    Network(String),
    /// This computer refused Notion's certificate, so the request was never sent. Not fatal: like
    /// a network error, it fails the request it came from, and the next poll tries again.
    UntrustedCertificate(String),
}

impl NotionError {
    /// Whether this ends the run rather than skipping one note.
    ///
    /// Only a rejected token qualifies. Everything else is either that note's problem or a
    /// transient condition the next poll will find resolved — and the app is offline-first,
    /// so being unable to reach Notion is an ordinary state, not an error to escalate.
    pub fn is_fatal(&self) -> bool {
        matches!(self, NotionError::Unauthorized(_))
    }

    pub fn message(&self) -> String {
        match self {
            NotionError::Local(detail) => {
                format!("Could not save Notion publisher state: {detail}")
            }
            NotionError::Unauthorized(detail) => {
                format!("Notion rejected the connection: {detail}")
            }
            NotionError::Validation(detail) => format!("Notion refused the request: {detail}"),
            NotionError::RateLimited => {
                "Notion is rate limiting this workspace; deferred to the next sync".into()
            }
            NotionError::NotFound(detail) => format!("Not found in Notion: {detail}"),
            NotionError::Api { status, message } => format!("Notion returned {status}: {message}"),
            NotionError::Network(detail) => format!("Could not reach Notion: {detail}"),
            NotionError::UntrustedCertificate(detail) => {
                format!("Notion's certificate is not trusted by this computer: {detail}")
            }
        }
    }
}

impl std::fmt::Display for NotionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

/// A page the integration can see, for the setup picker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VisiblePage {
    pub id: String,
    pub title: String,
}

/// Spaces requests so the published average is never exceeded.
///
/// One publisher means one pacer, which is the reason a single machine publishes: two
/// machines pacing themselves independently would each stay under the limit and together
/// exceed it.
struct Pacer {
    interval: Duration,
    last: Mutex<Option<Instant>>,
}

impl Pacer {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Mutex::new(None),
        }
    }

    async fn wait(&self) {
        let mut last = self.last.lock().await;
        if let Some(previous) = *last {
            let elapsed = previous.elapsed();
            if elapsed < self.interval {
                tokio::time::sleep(self.interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }
}

pub struct NotionClient {
    http: reqwest::Client,
    token: String,
    base: String,
    pacer: Arc<Pacer>,
    /// Every request attempted, retries included, even one that failed to connect.
    ///
    /// Counted rather than inferred, because "an unchanged vault costs no API calls" is a
    /// claim the design rests on and the only honest evidence for it is a count of zero.
    requests: AtomicU64,
}

impl NotionClient {
    /// A client for Notion's API, or why one cannot be built.
    ///
    /// Building it can fail: on Linux it reads the system's certificates and fails when there are
    /// none. The caller reports that as a Notion error.
    pub fn new(token: impl Into<String>) -> Result<Self, String> {
        Self::with_base(token, API_BASE, MIN_INTERVAL)
    }

    /// Construct against another base URL and pace, for tests.
    ///
    /// The interval is a parameter rather than a constant so a test can exercise pacing
    /// without spending a real second per request.
    pub fn with_base(
        token: impl Into<String>,
        base: impl Into<String>,
        interval: Duration,
    ) -> Result<Self, String> {
        let http = crate::tls::client_builder()
            // Notion's API does not redirect. Following one would let a failure to
            // connect to the redirect target pass for the original request never
            // having been sent, and a landed `POST` would be retried.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| {
                format!(
                    "Could not prepare the connection to Notion: {}",
                    crate::tls::build_failure(&error)
                )
            })?;
        Ok(Self {
            http,
            token: token.into(),
            base: base.into().trim_end_matches('/').to_string(),
            pacer: Arc::new(Pacer::new(interval)),
            requests: AtomicU64::new(0),
        })
    }

    /// How many requests this client has attempted, retries included.
    pub fn requests_sent(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Every request to Notion goes through here.
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, NotionError> {
        let url = format!("{}{}", self.base, path);
        // Separate budgets: a failure to connect must not use up a rate-limit retry, nor
        // turn into `RateLimited` once the rate-limit retries are spent.
        let mut rate_limits = 0;
        let mut connect_failures = 0;

        loop {
            self.pacer.wait().await;
            self.requests.fetch_add(1, Ordering::Relaxed);

            let mut builder = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.token)
                .header("Notion-Version", API_VERSION);
            if let Some(payload) = &body {
                builder = builder.json(payload);
            }

            let response = match builder.send().await {
                Ok(response) => response,
                // Only a failure to connect (DNS, TCP, TLS, or the connect timeout) is
                // retried: Notion never saw that request, so trying again cannot create a
                // second database or page. Anything later may have landed, and a `POST`
                // must not be repeated on a guess. A refused certificate is one of these: it
                // ends the TLS handshake, before any of the request is sent.
                Err(error) if error.is_connect() && connect_failures < CONNECT_RETRIES => {
                    let wait = Duration::from_millis(500 * 2_u64.pow(connect_failures));
                    connect_failures += 1;
                    log::warn!(
                        "Could not connect to Notion ({}); retrying in {wait:?}",
                        cause_chain(&error)
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Err(error) => {
                    return Err(match crate::tls::untrusted_certificate(&error) {
                        Some(reason) => NotionError::UntrustedCertificate(reason.to_string()),
                        None => NotionError::Network(cause_chain(&error)),
                    })
                }
            };

            let status = response.status();
            // 529 is Notion being overloaded rather than us being greedy, and the docs say
            // to treat it exactly as a 429.
            if status.as_u16() == 429 || status.as_u16() == 529 {
                if rate_limits == MAX_RETRIES {
                    return Err(NotionError::RateLimited);
                }
                let wait = retry_after(response.headers(), rate_limits);
                if wait > MAX_BACKOFF {
                    return Err(NotionError::RateLimited);
                }
                rate_limits += 1;
                log::warn!("Notion asked to wait {:?}; retrying", wait);
                tokio::time::sleep(wait).await;
                continue;
            }

            // A connection lost while the body arrives is as unknown an outcome as one lost
            // before the headers, so it is a network error, never an empty answer (#186).
            // The status already says what happened to a refused request, so only a success
            // whose body is lost is left unknown.
            let text = match response.text().await {
                Ok(text) => text,
                Err(error) if status.is_success() => {
                    return Err(NotionError::Network(cause_chain(&error)))
                }
                Err(_) => String::new(),
            };
            let parsed: Value = match serde_json::from_str(&text) {
                Ok(parsed) => parsed,
                Err(_) if status.is_success() && !text.is_empty() => {
                    return Err(NotionError::Api {
                        status: status.as_u16(),
                        message: "Notion sent a response that could not be read".into(),
                    });
                }
                Err(_) => json!({}),
            };

            if status.is_success() {
                return Ok(parsed);
            }

            // Only Notion's own `message`, never a raw body: a proxy's error page is not
            // Notion's, and a raw body must not reach the log (docs/log-privacy.md, rule 3).
            let message = parsed
                .get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("no readable message (HTTP {})", status.as_u16()));

            return Err(match status.as_u16() {
                401 => NotionError::Unauthorized(message),
                400 | 409 => NotionError::Validation(message),
                403 => NotionError::Unauthorized(message),
                404 => NotionError::NotFound(message),
                other => NotionError::Api {
                    status: other,
                    message,
                },
            });
        }
    }

    /// Confirm the token works, returning the connection's name for the Settings panel.
    pub async fn whoami(&self) -> Result<String, NotionError> {
        let response = self
            .request(reqwest::Method::GET, "/users/me", None)
            .await?;
        Ok(response
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("Notion")
            .to_string())
    }

    /// Pages the integration has been given access to.
    ///
    /// Setup uses this instead of asking for a pasted page URL: the integration can only
    /// see pages the user has explicitly shared with it, so this list is exactly the set of
    /// valid answers, and no id can be mistyped.
    pub async fn visible_pages(&self) -> Result<Vec<VisiblePage>, NotionError> {
        let body = json!({
            "filter": { "value": "page", "property": "object" },
            "page_size": 100,
        });
        let response = self
            .request(reqwest::Method::POST, "/search", Some(body))
            .await?;

        Ok(response
            .get("results")
            .and_then(|r| r.as_array())
            .map(|results| {
                results
                    .iter()
                    .filter(|item| item["object"] == json!("page"))
                    .filter_map(|item| {
                        let id = item["id"].as_str()?.to_string();
                        Some(VisiblePage {
                            title: page_title(item).unwrap_or_else(|| "Untitled".into()),
                            id,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Create one PARA database under `parent_page_id`.
    ///
    /// The marker in the description is written for #58, which reclaims databases created by
    /// a previous install; a database created without it could never be recognised later.
    pub async fn create_database(
        &self,
        parent_page_id: &str,
        title: &str,
    ) -> Result<DatabaseLink, NotionError> {
        let body = json!({
            "parent": { "type": "page_id", "page_id": parent_page_id },
            "title": [{ "type": "text", "text": { "content": title } }],
            "description": [{ "type": "text", "text": { "content": MARKER } }],
            "initial_data_source": { "properties": database_schema() },
        });

        let response = self
            .request(reqwest::Method::POST, "/databases", Some(body))
            .await?;

        let database_id = response["id"]
            .as_str()
            .ok_or_else(|| NotionError::Validation("Notion returned no database id".into()))?
            .to_string();

        // Pages are parented to a data source, not to the database, so a database without
        // one is unusable and must not be recorded as if setup succeeded.
        let data_source_id = response["data_sources"][0]["id"]
            .as_str()
            .ok_or_else(|| {
                NotionError::Validation(
                    "Notion created the database without a data source, so no page can be added to it"
                        .into(),
                )
            })?
            .to_string();

        Ok(DatabaseLink {
            database_id,
            data_source_id,
        })
    }

    /// The databases directly under a page, as `(database id, title)`.
    pub async fn child_databases(
        &self,
        parent_page_id: &str,
    ) -> Result<Vec<(String, String)>, NotionError> {
        let mut databases = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut path = format!("/blocks/{parent_page_id}/children?page_size=100");
            if let Some(next) = &cursor {
                path.push_str(&format!("&start_cursor={next}"));
            }
            let response = self.request(reqwest::Method::GET, &path, None).await?;
            for block in results(&response)? {
                if block["type"] != json!("child_database") {
                    continue;
                }
                if let (Some(id), Some(title)) = (
                    block["id"].as_str(),
                    block["child_database"]["title"].as_str(),
                ) {
                    databases.push((id.to_string(), title.to_string()));
                }
            }
            match (
                response["has_more"].as_bool(),
                response["next_cursor"].as_str(),
            ) {
                (Some(true), Some(next)) => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(databases)
    }

    /// A database this app created, or `None` for one it did not or one in the trash.
    async fn managed_database(
        &self,
        database_id: &str,
    ) -> Result<Option<DatabaseLink>, NotionError> {
        let response = self
            .request(
                reqwest::Method::GET,
                &format!("/databases/{database_id}"),
                None,
            )
            .await?;
        let description: String = response["description"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|run| run["plain_text"].as_str())
            .collect();
        let trashed = response["in_trash"].as_bool() == Some(true)
            || response["archived"].as_bool() == Some(true);
        if description != MARKER || trashed {
            return Ok(None);
        }
        Ok(response["data_sources"][0]["id"]
            .as_str()
            .map(|data_source_id| DatabaseLink {
                database_id: database_id.to_string(),
                data_source_id: data_source_id.to_string(),
            }))
    }

    /// A database created under `parent_page_id` since `existing` was listed, with this title
    /// and the managed marker: the one a create whose response was lost made (#186).
    ///
    /// Looked for several times, because a database that did land can take a moment to be
    /// listed. ponytail: `LOST_CONNECTION_LOOKUPS` × `LOST_CONNECTION_SETTLE` is a guess at
    /// Notion's worst visibility delay; past it, absence is taken as "did not land".
    pub async fn find_new_database(
        &self,
        parent_page_id: &str,
        title: &str,
        existing: &[String],
    ) -> Result<Option<DatabaseLink>, NotionError> {
        for _ in 0..LOST_CONNECTION_LOOKUPS {
            tokio::time::sleep(LOST_CONNECTION_SETTLE).await;
            for (database_id, found_title) in self.child_databases(parent_page_id).await? {
                if found_title != title || existing.contains(&database_id) {
                    continue;
                }
                if let Some(link) = self.managed_database(&database_id).await? {
                    return Ok(Some(link));
                }
            }
        }
        Ok(None)
    }

    /// Find a page by the note id it carries, which is how a lost map is rebuilt.
    pub async fn find_page_by_note_id(
        &self,
        data_source_id: &str,
        note_id: &str,
    ) -> Result<Option<String>, NotionError> {
        let body = json!({
            "filter": {
                "property": NOTE_ID_PROPERTY,
                "rich_text": { "equals": note_id },
            },
            "page_size": 1,
        });
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/data_sources/{data_source_id}/query"),
                Some(body),
            )
            .await?;

        Ok(results(&response)?
            .first()
            .and_then(|page| page["id"].as_str())
            .map(str::to_string))
    }

    /// Every page in a data source, as `(page id, note id)`.
    ///
    /// This is the rebuild the map depends on: the note id travels to Notion as a property,
    /// so what Notion already holds can always be recovered from Notion itself. Paginated at
    /// Notion's maximum of 100, so a data source of a thousand pages is ten requests.
    pub async fn list_note_pages(
        &self,
        data_source_id: &str,
    ) -> Result<Vec<(String, String)>, NotionError> {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let mut body = json!({ "page_size": 100 });
            if let Some(next) = &cursor {
                body["start_cursor"] = json!(next);
            }
            let response = self
                .request(
                    reqwest::Method::POST,
                    &format!("/data_sources/{data_source_id}/query"),
                    Some(body),
                )
                .await?;

            for page in results(&response)? {
                let Some(page_id) = page["id"].as_str() else {
                    continue;
                };
                let note_id: String = page["properties"][NOTE_ID_PROPERTY]["rich_text"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|run| run["plain_text"].as_str())
                    .collect();
                // A page without a note id was not made by this app — someone added it by
                // hand. It is never adopted and never touched.
                if !note_id.is_empty() {
                    pages.push((page_id.to_string(), note_id));
                }
            }

            match (
                response["has_more"].as_bool(),
                response["next_cursor"].as_str(),
            ) {
                (Some(true), Some(next)) => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(pages)
    }

    pub async fn create_page(
        &self,
        data_source_id: &str,
        properties: Value,
        children: Vec<Value>,
    ) -> Result<String, NotionError> {
        let body = json!({
            "parent": { "type": "data_source_id", "data_source_id": data_source_id },
            "properties": properties,
            "children": children,
        });
        let response = self
            .request(reqwest::Method::POST, "/pages", Some(body))
            .await?;

        response["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| NotionError::Validation("Notion returned no page id".into()))
    }

    pub async fn append_blocks(
        &self,
        page_id: &str,
        blocks: Vec<Value>,
    ) -> Result<(), NotionError> {
        if blocks.is_empty() {
            return Ok(());
        }
        self.request(
            reqwest::Method::PATCH,
            &format!("/blocks/{page_id}/children"),
            Some(json!({ "children": blocks })),
        )
        .await
        .map(|_| ())
    }

    pub async fn update_properties(
        &self,
        page_id: &str,
        properties: Value,
    ) -> Result<(), NotionError> {
        self.request(
            reqwest::Method::PATCH,
            &format!("/pages/{page_id}"),
            Some(json!({ "properties": properties })),
        )
        .await
        .map(|_| ())
    }

    /// Remove every block on the page, so new content can replace it.
    ///
    /// One call rather than deleting each block: a note of two hundred blocks would
    /// otherwise cost two hundred requests to update, which at three per second is over a
    /// minute for one edited note.
    pub async fn erase_content(&self, page_id: &str) -> Result<(), NotionError> {
        self.request(
            reqwest::Method::PATCH,
            &format!("/pages/{page_id}"),
            Some(json!({ "erase_content": true })),
        )
        .await
        .map(|_| ())
    }

    /// Move a page to another data source, preserving its identity.
    ///
    /// **The caller must rewrite the page's properties afterwards.** A move drops
    /// `multi_select` values, because their options are registered on the data source that
    /// owns them and the target has never seen them. Verified against the live API; see
    /// `docs/reports/spike-notion-move-2026-09-10.md`.
    pub async fn move_page(&self, page_id: &str, data_source_id: &str) -> Result<(), NotionError> {
        self.request(
            reqwest::Method::POST,
            &format!("/pages/{page_id}/move"),
            Some(json!({
                "parent": { "type": "data_source_id", "data_source_id": data_source_id }
            })),
        )
        .await
        .map(|_| ())
    }

    /// Move a page to Notion's trash, where it is recoverable for 30 days.
    pub async fn trash_page(&self, page_id: &str) -> Result<(), NotionError> {
        self.request(
            reqwest::Method::PATCH,
            &format!("/pages/{page_id}"),
            Some(json!({ "in_trash": true })),
        )
        .await
        .map(|_| ())
    }
}

/// The schema every PARA database is created with.
///
/// No `Category` property: the database *is* the category, and a second copy of that fact
/// is one more thing to keep correct when a note moves between them.
pub fn database_schema() -> Value {
    json!({
        "Name": { "title": {} },
        NOTE_ID_PROPERTY: { "rich_text": {} },
        "Tags": { "multi_select": {} },
        "Created": { "date": {} },
        "Modified": { "date": {} },
    })
}

/// Pull a readable title out of a page object, whatever its title property is called.
/// A list response's `results`. A reply without them is refused rather than read as empty:
/// "nothing found" is what makes a lookup create again.
fn results(response: &Value) -> Result<&Vec<Value>, NotionError> {
    response["results"]
        .as_array()
        .ok_or_else(|| NotionError::Validation("Notion returned a list without results".into()))
}

fn page_title(page: &Value) -> Option<String> {
    let properties = page.get("properties")?.as_object()?;
    for value in properties.values() {
        if value.get("type").and_then(|t| t.as_str()) == Some("title") {
            let text: String = value
                .get("title")?
                .as_array()?
                .iter()
                .filter_map(|run| run["plain_text"].as_str())
                .collect();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// An error and everything underneath it.
///
/// reqwest's own message for a failed send is "error sending request for url (…)", which
/// names what failed but never why — the timeout, the DNS failure, or the TLS problem is
/// only in the source chain. Shown in Settings, the bare message leaves the user nothing to
/// act on.
fn cause_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// How long to wait after a 429, honouring `Retry-After` when Notion sends one.
fn retry_after(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        // No header is not licence to retry immediately: back off on our own schedule
        // rather than adding to the pressure that produced the 429.
        .unwrap_or_else(|| Duration::from_millis(500 * 2_u64.pow(attempt)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};

    /// A server that answers a scripted sequence of responses, one per request, recording
    /// each request it received. Modelled on the probe tests' one-shot server (#17).
    fn scripted_server(responses: Vec<(&str, &str)>) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("read test server address");
        let (tx, rx) = mpsc::channel();
        let responses: Vec<(String, String)> = responses
            .into_iter()
            .map(|(status, body)| (status.to_string(), body.to_string()))
            .collect();

        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));

                let mut request = Vec::new();
                let mut buffer = [0_u8; 2048];
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    // Stop once headers and any declared body have arrived.
                    if let Some(index) = text.find("\r\n\r\n") {
                        let declared = text
                            .to_ascii_lowercase()
                            .split("content-length:")
                            .nth(1)
                            .and_then(|rest| {
                                rest.split("\r\n").next()?.trim().parse::<usize>().ok()
                            })
                            .unwrap_or(0);
                        if request.len() >= index + 4 + declared {
                            break;
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
                // Hang up without answering: the request arrived, and its response is lost.
                if status == "DROP" {
                    continue;
                }
                // "TRUNCATE <status>": promise more body than is sent, then hang up.
                if let Some(real) = status.strip_prefix("TRUNCATE ") {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {real}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len() + 100
                        )
                        .as_bytes(),
                    );
                    continue;
                }

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        (format!("http://{address}"), rx)
    }

    fn client(base: &str) -> NotionClient {
        crate::tls::install_crypto_provider();
        // A near-zero interval: pacing is exercised by its own test, and every other test
        // would otherwise pay a third of a second per request.
        NotionClient::with_base("ntn_test", base, Duration::from_millis(1))
            .expect("build the test client")
    }

    #[tokio::test]
    async fn a_request_carries_the_token_and_the_pinned_api_version() {
        // The version is not cosmetic: the move endpoint exists only on this one.
        let (base, requests) = scripted_server(vec![("200 OK", r#"{"name":"Spike"}"#)]);
        let name = client(&base).whoami().await.unwrap();

        let request = requests.recv().unwrap();
        assert!(
            request.contains("authorization: Bearer ntn_test")
                || request.contains("Authorization: Bearer ntn_test")
        );
        assert!(request
            .to_lowercase()
            .contains(&format!("notion-version: {API_VERSION}").to_lowercase()));
        assert_eq!(name, "Spike");
    }

    #[tokio::test]
    async fn a_rejected_token_is_fatal_and_never_retried() {
        // Retrying a revoked token spends a shared workspace budget on a certain failure.
        let (base, _requests) = scripted_server(vec![(
            "401 Unauthorized",
            r#"{"message":"API token is invalid."}"#,
        )]);

        let error = client(&base).whoami().await.unwrap_err();
        assert!(error.is_fatal());
        assert!(matches!(error, NotionError::Unauthorized(_)));
        assert!(error.message().contains("API token is invalid."));
    }

    #[tokio::test]
    async fn losing_access_to_the_workspace_reads_as_a_connection_problem() {
        // 403 means the integration was disconnected from the pages, which the user fixes
        // the same way they fix a bad token — by reconnecting.
        let (base, _r) = scripted_server(vec![("403 Forbidden", r#"{"message":"no access"}"#)]);
        let error = client(&base).whoami().await.unwrap_err();
        assert!(error.is_fatal());
    }

    #[tokio::test]
    async fn a_rejected_request_is_one_notes_problem_not_the_runs() {
        let (base, _r) = scripted_server(vec![(
            "400 Bad Request",
            r#"{"message":"body.children[0] is not valid"}"#,
        )]);

        let error = client(&base)
            .create_page("ds", json!({}), vec![])
            .await
            .unwrap_err();

        assert!(
            !error.is_fatal(),
            "one bad note must not halt the publisher"
        );
        assert!(matches!(error, NotionError::Validation(_)));
    }

    #[tokio::test]
    async fn being_rate_limited_waits_the_requested_time_and_then_succeeds() {
        let (base, _r) = scripted_server(vec![
            ("429 Too Many Requests", r#"{"message":"rate_limited"}"#),
            ("200 OK", r#"{"name":"Spike"}"#),
        ]);

        let started = std::time::Instant::now();
        let name = client(&base).whoami().await.unwrap();

        assert_eq!(name, "Spike");
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "a 429 without Retry-After must still back off, not retry immediately"
        );
    }

    #[tokio::test]
    async fn notion_being_overloaded_is_handled_exactly_like_a_rate_limit() {
        // The docs say to treat 529 identically to 429.
        let (base, _r) = scripted_server(vec![
            ("529 Site Overloaded", r#"{"message":"service_overload"}"#),
            ("200 OK", r#"{"name":"Spike"}"#),
        ]);

        assert_eq!(client(&base).whoami().await.unwrap(), "Spike");
    }

    #[tokio::test]
    async fn a_persistent_rate_limit_gives_up_rather_than_blocking_forever() {
        let responses = vec![("429 Too Many Requests", r#"{"message":"rate_limited"}"#); 6];
        let (base, _r) = scripted_server(responses);

        let error = client(&base).whoami().await.unwrap_err();
        assert_eq!(error, NotionError::RateLimited);
        assert!(!error.is_fatal(), "the next poll should simply try again");
    }

    #[tokio::test]
    async fn an_unreachable_notion_is_an_ordinary_offline_state() {
        // The app is offline-first; being unable to reach Notion is not an error to
        // escalate, and must never be mistaken for a bad token.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);

        let error = client(&format!("http://{address}"))
            .whoami()
            .await
            .unwrap_err();

        assert!(matches!(error, NotionError::Network(_)));
        assert!(!error.is_fatal());
    }

    #[tokio::test]
    async fn a_failure_to_connect_is_retried_before_notion_counts_as_unreachable() {
        // Nothing listens on the port, so every attempt fails before a request is sent.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = client(&format!("http://{address}"));

        let error = client.whoami().await.unwrap_err();

        assert!(matches!(error, NotionError::Network(_)));
        assert_eq!(client.requests_sent(), 1 + u64::from(CONNECT_RETRIES));
    }

    #[tokio::test]
    async fn a_failure_to_connect_after_the_rate_limit_retries_is_still_a_network_error() {
        // The server answers four 429s and then stops listening, so the fifth attempt fails
        // to connect. Its own retries follow, and the error is the network's, not the rate
        // limit's.
        let responses = vec![("429 Too Many Requests", r#"{"message":"rate_limited"}"#); 4];
        let (base, _r) = scripted_server(responses);
        let client = client(&base);

        let error = client.whoami().await.unwrap_err();

        assert!(matches!(error, NotionError::Network(_)), "{error:?}");
        assert_eq!(
            client.requests_sent(),
            u64::from(MAX_RETRIES) + 1 + u64::from(CONNECT_RETRIES)
        );
    }

    #[tokio::test]
    async fn a_refused_certificate_is_named_and_never_reaches_notion() {
        let (server, received) = crate::tls::test_support::self_signed_server();
        let client = client(&crate::tls::test_support::localhost_url(server));

        let error = client
            .request(reqwest::Method::POST, "/pages", None)
            .await
            .unwrap_err();

        assert!(
            matches!(error, NotionError::UntrustedCertificate(_)),
            "{error:?}"
        );
        assert!(!error.is_fatal(), "the next poll should simply try again");
        assert!(
            error
                .message()
                .starts_with("Notion's certificate is not trusted by this computer"),
            "{}",
            error.message()
        );
        // Refused in the handshake, so it is retried like any failure to connect, and the
        // `POST` itself never arrives, so nothing can land twice.
        assert_eq!(client.requests_sent(), 1 + u64::from(CONNECT_RETRIES));
        assert!(
            !received.try_iter().any(|answered| answered),
            "no request may reach a server whose certificate was refused"
        );
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_a_landed_post_is_never_repeated() {
        // The POST lands and is answered with a redirect to a port nothing listens on.
        // Following it would fail to connect, and that must not read as the POST unsent.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let unreachable = closed.local_addr().unwrap();
        drop(closed);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, received) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buffer = [0_u8; 2048];
                let _ = stream.read(&mut buffer);
                let _ = tx.send(());
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 303 See Other\r\nLocation: http://{unreachable}/pages\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
            }
        });
        let client = client(&format!("http://{address}"));

        let error = client
            .request(reqwest::Method::POST, "/pages", None)
            .await
            .unwrap_err();

        assert!(
            matches!(error, NotionError::Api { status: 303, .. }),
            "{error:?}"
        );
        assert_eq!(received.try_iter().count(), 1, "the POST was sent again");
    }

    #[tokio::test]
    async fn a_connection_lost_after_the_request_was_sent_is_never_retried() {
        // The server reads the whole request and hangs up without answering. For a
        // `POST` the first attempt may have landed, so a retry could duplicate it.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut buffer = [0_u8; 2048];
                while !String::from_utf8_lossy(&request).contains("\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
            }
        });
        let client = client(&format!("http://{address}"));

        let error = client
            .request(reqwest::Method::POST, "/pages", None)
            .await
            .unwrap_err();

        assert!(matches!(error, NotionError::Network(_)));
        assert_eq!(client.requests_sent(), 1);
    }

    #[tokio::test]
    async fn requests_are_spaced_to_stay_under_three_per_second() {
        let (base, _r) = scripted_server(vec![
            ("200 OK", r#"{"name":"a"}"#),
            ("200 OK", r#"{"name":"b"}"#),
            ("200 OK", r#"{"name":"c"}"#),
        ]);
        crate::tls::install_crypto_provider();
        let client = NotionClient::with_base("t", &base, Duration::from_millis(120))
            .expect("build the test client");

        let started = std::time::Instant::now();
        client.whoami().await.unwrap();
        client.whoami().await.unwrap();
        client.whoami().await.unwrap();

        assert!(
            started.elapsed() >= Duration::from_millis(240),
            "three requests must span at least two intervals, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn creating_a_database_records_both_ids() {
        // Pages are parented to the data source; the database id is what the user sees.
        let (base, requests) = scripted_server(vec![(
            "200 OK",
            r#"{"id":"db-1","data_sources":[{"id":"ds-1","name":"Projects"}]}"#,
        )]);

        let link = client(&base)
            .create_database("parent-page", "Projects")
            .await
            .unwrap();

        assert_eq!(link.database_id, "db-1");
        assert_eq!(link.data_source_id, "ds-1");

        let request = requests.recv().unwrap();
        assert!(request.contains("parent-page"));
        assert!(
            request.contains(NOTE_ID_PROPERTY),
            "the schema must carry Note ID"
        );
        assert!(
            request.contains("Managed by Second Brain"),
            "the marker must be written, or the database can never be recognised (#58, #186)"
        );
    }

    #[tokio::test]
    async fn a_database_without_a_data_source_is_refused_rather_than_recorded() {
        // Recording it would mark setup complete for a database no page can be added to.
        let (base, _r) = scripted_server(vec![("200 OK", r#"{"id":"db-1"}"#)]);

        let error = client(&base)
            .create_database("parent", "Projects")
            .await
            .unwrap_err();

        assert!(matches!(error, NotionError::Validation(_)));
    }

    const NO_CHILDREN: &str = r#"{"results":[],"has_more":false}"#;

    fn children(databases: &[(&str, &str)]) -> String {
        let blocks: Vec<Value> = databases
            .iter()
            .map(|(id, title)| {
                json!({ "id": id, "type": "child_database", "child_database": { "title": title } })
            })
            .collect();
        json!({ "results": blocks, "has_more": false }).to_string()
    }

    fn managed(id: &str) -> String {
        json!({
            "id": id,
            "description": [{ "plain_text": MARKER }],
            "data_sources": [{ "id": format!("ds-{id}") }],
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_new_database_is_found_even_when_it_shows_up_late() {
        let listed = children(&[("db-landed", "Projects")]);
        let found = managed("db-landed");
        let (base, _r) = scripted_server(vec![
            ("200 OK", NO_CHILDREN),
            ("200 OK", &listed),
            ("200 OK", &found),
        ]);

        let link = client(&base)
            .find_new_database("parent", "Projects", &[])
            .await
            .unwrap();

        assert_eq!(
            link.map(|link| link.database_id).as_deref(),
            Some("db-landed")
        );
    }

    #[tokio::test]
    async fn an_older_or_unmarked_database_is_never_taken_for_a_new_one() {
        // An older database with the same title may belong to another vault publishing under
        // this page, and one without the marker is not this app's.
        let listed = children(&[("db-older", "Projects"), ("db-by-hand", "Projects")]);
        let by_hand =
            json!({ "id": "db-by-hand", "description": [], "data_sources": [{ "id": "ds-x" }] })
                .to_string();
        let mut responses = Vec::new();
        for _ in 0..LOST_CONNECTION_LOOKUPS {
            responses.push(("200 OK", listed.as_str()));
            responses.push(("200 OK", by_hand.as_str()));
        }
        let (base, _r) = scripted_server(responses);

        let found = client(&base)
            .find_new_database("parent", "Projects", &["db-older".to_string()])
            .await
            .unwrap();

        assert_eq!(found, None);
    }

    #[tokio::test]
    async fn a_list_without_results_is_refused_rather_than_read_as_empty() {
        // Read as empty, it would say the database did not land and a second would be made.
        let (base, _r) = scripted_server(vec![("200 OK", r#"{"object":"list"}"#)]);

        let error = client(&base).child_databases("parent").await.unwrap_err();

        assert!(matches!(error, NotionError::Validation(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_connection_lost_while_the_body_arrives_is_a_network_error() {
        let (base, _r) = scripted_server(vec![("TRUNCATE 200 OK", r#"{"results":[]"#)]);

        let error = client(&base).child_databases("parent").await.unwrap_err();

        assert!(matches!(error, NotionError::Network(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_refusal_whose_body_is_cut_off_is_still_a_refusal() {
        // The status already says the request was refused, so it must not be retried as if
        // its outcome were unknown.
        let (base, _r) = scripted_server(vec![
            ("TRUNCATE 400 Bad Request", r#"{"message":"bad"#),
            ("TRUNCATE 401 Unauthorized", r#"{"message":"bad"#),
        ]);
        let client = client(&base);

        let refused = client.child_databases("parent").await.unwrap_err();
        let rejected = client.child_databases("parent").await.unwrap_err();

        assert!(matches!(refused, NotionError::Validation(_)), "{refused:?}");
        assert!(
            matches!(rejected, NotionError::Unauthorized(_)),
            "{rejected:?}"
        );
    }

    #[tokio::test]
    async fn an_error_body_that_is_not_notions_is_never_repeated_verbatim() {
        // A proxy's error page is not Notion's message, and a raw body must not reach the log.
        let (base, _r) = scripted_server(vec![(
            "502 Bad Gateway",
            "<html>upstream secret-path</html>",
        )]);

        let error = client(&base).whoami().await.unwrap_err();

        assert_eq!(
            error,
            NotionError::Api {
                status: 502,
                message: "no readable message (HTTP 502)".into()
            }
        );
    }

    #[tokio::test]
    async fn a_page_is_found_by_its_note_id() {
        let (base, requests) =
            scripted_server(vec![("200 OK", r#"{"results":[{"id":"page-9"}]}"#)]);

        let found = client(&base)
            .find_page_by_note_id("ds-1", "note-abc")
            .await
            .unwrap();

        assert_eq!(found.as_deref(), Some("page-9"));
        let request = requests.recv().unwrap();
        assert!(request.contains("/data_sources/ds-1/query"));
        assert!(request.contains("note-abc"));
    }

    #[tokio::test]
    async fn a_note_with_no_page_yet_reports_none_rather_than_failing() {
        let (base, _r) = scripted_server(vec![("200 OK", r#"{"results":[]}"#)]);
        assert_eq!(
            client(&base)
                .find_page_by_note_id("ds-1", "note-abc")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn moving_a_page_targets_the_data_source_not_the_database() {
        // Using database_id starts failing the moment a database gains a second data
        // source, which the API docs warn about explicitly.
        let (base, requests) = scripted_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);

        client(&base)
            .move_page("page-1", "ds-target")
            .await
            .unwrap();

        let request = requests.recv().unwrap();
        assert!(request.contains("/pages/page-1/move"));
        assert!(request.contains("data_source_id"));
        assert!(request.contains("ds-target"));
    }

    #[tokio::test]
    async fn erasing_content_is_one_request_rather_than_one_per_block() {
        // A 200-block note would otherwise cost 200 requests to update, over a minute at
        // three per second.
        let (base, requests) = scripted_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);

        client(&base).erase_content("page-1").await.unwrap();

        let request = requests.recv().unwrap();
        assert!(request.contains("erase_content"));
        assert!(request.contains("PATCH /pages/page-1"));
    }

    #[tokio::test]
    async fn trashing_a_page_is_recoverable_rather_than_destructive() {
        let (base, requests) = scripted_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);

        client(&base).trash_page("page-1").await.unwrap();

        let request = requests.recv().unwrap();
        assert!(request.contains("in_trash"));
    }

    #[tokio::test]
    async fn appending_no_blocks_makes_no_request_at_all() {
        // An empty note is common — a title and nothing else — and must not cost a call.
        let (base, _r) = scripted_server(vec![]);
        assert!(client(&base).append_blocks("page-1", vec![]).await.is_ok());
    }

    #[tokio::test]
    async fn the_page_picker_lists_titles_the_user_will_recognise() {
        let body = r#"{"results":[
            {"object":"page","id":"p1","properties":{"title":{"type":"title","title":[{"plain_text":"Second Brain"}]}}},
            {"object":"page","id":"p2","properties":{"Name":{"type":"title","title":[{"plain_text":"Other"}]}}}
        ]}"#;
        let (base, _r) = scripted_server(vec![("200 OK", body)]);

        let pages = client(&base).visible_pages().await.unwrap();

        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].title, "Second Brain");
        // The title property is not always called "title", so it is found by type.
        assert_eq!(pages[1].title, "Other");
    }

    #[tokio::test]
    async fn a_page_with_no_readable_title_is_still_offered() {
        // Dropping it would hide the only page the user shared, leaving setup impossible
        // with no explanation.
        let body = r#"{"results":[{"object":"page","id":"p1","properties":{}}]}"#;
        let (base, _r) = scripted_server(vec![("200 OK", body)]);

        let pages = client(&base).visible_pages().await.unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].title, "Untitled");
    }

    #[test]
    fn a_retry_after_header_is_honoured_over_our_own_backoff() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        assert_eq!(retry_after(&headers, 0), Duration::from_secs(7));
    }

    #[test]
    fn a_missing_retry_after_backs_off_rather_than_retrying_immediately() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after(&headers, 0), Duration::from_millis(500));
        assert_eq!(retry_after(&headers, 2), Duration::from_millis(2000));
    }

    #[test]
    fn the_schema_has_no_category_property() {
        // The database is the category; a second copy is one more thing to keep correct
        // when a note moves.
        let schema = database_schema();
        assert!(schema.get("Category").is_none());
        assert!(schema.get(NOTE_ID_PROPERTY).is_some());
        assert!(schema.get("Name").is_some());
    }

    /// Only Linux can be made to have no system certificates.
    #[cfg(target_os = "linux")]
    #[test]
    fn with_no_system_certificates_no_client_is_built_and_the_reason_is_given() {
        const TEST: &str = "notion::client::tests::with_no_system_certificates_no_client_is_built_and_the_reason_is_given";
        if !crate::tls::test_support::in_fresh_process(TEST) {
            crate::tls::test_support::run_without_system_certificates(TEST);
            return;
        }
        crate::tls::install_crypto_provider();
        let error = NotionClient::new("ntn_test")
            .err()
            .expect("no client can check certificates here");

        assert!(
            error.starts_with("Could not prepare the connection to Notion: "),
            "{error}"
        );
        assert!(!error.contains("builder error"), "{error}");
    }
}
