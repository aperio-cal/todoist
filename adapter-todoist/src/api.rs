//! Client of Todoist's API v1, `https://api.todoist.com/api/v1`.
//!
//! Todoist is hosted in one place, so there is no address to set up: the
//! account is its API token, which the user finds in Todoist's settings under
//! Integrations → Developer and which stands until it is revoked. It goes
//! along with every request (`Authorization: Bearer …`).

use std::collections::HashSet;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::error::{TodoistError, TodoistResult};

/// Where Todoist is. Tests put a server of their own there
/// ([`TodoistClient::at`]).
const BASE_URL: &str = "https://api.todoist.com/api/v1";

/// The most rows a page of a list may have.
const PAGE: &str = "200";

#[derive(Clone)]
pub struct TodoistClient {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

impl TodoistClient {
    pub fn new(token: String, http: reqwest::Client) -> Self {
        Self::at(BASE_URL, token, http)
    }

    /// A client of the server at `base_url`.
    pub(crate) fn at(base_url: &str, token: String, http: reqwest::Client) -> Self {
        Self {
            base_url: base_url.to_owned(),
            token,
            http,
        }
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> TodoistResult<T> {
        let request = self.request(Method::GET, path)?.query(query);
        decode_json(request.send().await?).await
    }

    /// Every row of a list, which Todoist hands out in pages. One that moved to a later page
    /// meanwhile comes twice and counts once.
    pub async fn get_all<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> TodoistResult<Vec<T>> {
        #[derive(Deserialize)]
        struct Page {
            /// The completed tasks are called `items`, every other row is in `results`.
            #[serde(alias = "items")]
            results: Vec<Value>,
            #[serde(default)]
            next_cursor: Option<String>,
        }
        let (mut rows, mut ids) = (Vec::new(), HashSet::new());
        let (mut cursor, mut cursors) = (None::<String>, HashSet::new());
        loop {
            let mut asked = query.to_vec();
            asked.push(("limit", PAGE));
            asked.extend(cursor.as_deref().map(|it| ("cursor", it)));
            let page: Page = self.get_json(path, &asked).await?;
            for row in page.results {
                let is_new = row["id"]
                    .as_str()
                    .is_none_or(|id| ids.insert(id.to_owned()));
                if is_new {
                    rows.push(serde_json::from_value(row)?);
                }
            }
            let Some(next) = page.next_cursor.filter(|it| !it.is_empty()) else {
                return Ok(rows);
            };
            if !cursors.insert(next.clone()) {
                return Err(TodoistError::Protocol("a list that does not end".into()));
            }
            cursor = Some(next);
        }
    }

    pub async fn post_json<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &Value,
    ) -> TodoistResult<T> {
        let request = self.request(Method::POST, path)?.json(body);
        decode_json(request.send().await?).await
    }

    /// `POST /sync`, which takes a form: what to read, or the commands to carry out
    /// (`crate::commands`).
    pub async fn sync<T: DeserializeOwned>(&self, form: &[(&str, &str)]) -> TodoistResult<T> {
        let request = self.request(Method::POST, "/sync")?.form(form);
        decode_json(request.send().await?).await
    }

    pub async fn delete(&self, path: &str) -> TodoistResult<()> {
        let response = self.request(Method::DELETE, path)?.send().await?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(failure(response).await)
    }

    fn request(&self, method: Method, path: &str) -> TodoistResult<RequestBuilder> {
        // What comes behind it names a row.
        let of = path.split('/').nth(1);
        debug!(?method, of, "todoist request");
        let mut token = HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|e| TodoistError::Config(format!("auth header: {e}")))?;
        token.set_sensitive(true);
        let url = format!("{}{path}", self.base_url);
        Ok(self.http.request(method, url).header(AUTHORIZATION, token))
    }
}

/// `id` as a part of a path. Todoist's ids are letters and digits; anything else would name
/// another path.
pub(crate) fn in_path(id: &str) -> String {
    id.bytes()
        .map(|it| match it {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => char::from(it).to_string(),
            _ => format!("%{it:02X}"),
        })
        .collect()
}

/// The error a failed answer stands for: a 429 is busy, with the longer of
/// the waits it names ([`body_wait`], `Retry-After`) — never a shorter one
/// cutting it down; anything else is its status. Todoist may name a
/// `retry_after` on other errors too, a sign-in failure among them, where
/// it is no wait to keep (its docs: do not retry the same token).
///
/// A 429 is logged at info with what it named: the sentences never say how
/// long (decision 278), the log does.
async fn failure(response: Response) -> TodoistError {
    let status = response.status();
    let header = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = response.text().await.unwrap_or_default();
    if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return TodoistError::Http {
            status: status.as_u16(),
            message: trim_message(&text),
        };
    }
    let named = header
        .as_deref()
        .and_then(|v| cal_core::retry_after(v, chrono::Utc::now()));
    let body = serde_json::from_str(&text).unwrap_or_default();
    let retry_after = named.max(body_wait(&body));
    tracing::info!(
        retry_after_header = header.as_deref(),
        ?retry_after,
        "todoist asks to slow down"
    );
    TodoistError::Busy { retry_after }
}

/// The wait an error body names: `error_extra.retry_after`, in seconds,
/// a fraction allowed (the core keeps it in whole seconds, rounded up).
/// `None` for a body that names none — plain text, zero, a negative number,
/// anything but a number, or more seconds than a wait holds.
pub(crate) fn body_wait(body: &Value) -> Option<std::time::Duration> {
    let secs = body["error_extra"]["retry_after"].as_f64()?;
    std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|wait| !wait.is_zero())
}

/// The JSON of a 2xx answer, or the error another one stands for ([`failure`]). An answer that
/// cannot be read is not quoted: it may be somebody's, and `/user` names the token. At most the
/// error names a value of another kind than the one asked for.
async fn decode_json<T: DeserializeOwned>(response: Response) -> TodoistResult<T> {
    if response.status().is_success() {
        return Ok(serde_json::from_str(&response.text().await?)?);
    }
    Err(failure(response).await)
}

fn trim_message(text: &str) -> String {
    text.chars().take(300).collect()
}
