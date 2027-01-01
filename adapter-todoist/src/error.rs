//! Todoist-adapter errors.
//!
//! An error of Todoist's own is a JSON object: `{ "error_tag": "...",
//! "error": "...", "http_code": <int>, "error_code": <int>,
//! "error_extra": {...} }`, as the answer to a request or as what became of
//! one command (`crate::commands`). Its status decides what it is to the
//! core (`crate::to_core_error`), and its text goes along. The one part read
//! apart is a 429's wait, `error_extra.retry_after`, kept in
//! [`TodoistError::Busy`].

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TodoistError {
    #[error("network error: {0}")]
    Network(String),

    /// A request that never left: no connection could be made, so nothing
    /// reached Todoist, unlike [`TodoistError::Network`], where an answer was
    /// lost and the request may have been carried out. The core's
    /// `Error::unreached` (DESIGN-write-operations.md §4.3).
    #[error("network error: {0}")]
    Unreached(String),

    #[error("Todoist returned HTTP {status}: {message}")]
    Http { status: u16, message: String },

    /// Todoist turned the request away for throttling: a 429, which did
    /// nothing (decision 270). `retry_after` is the wait it named (§9.4.5a,
    /// `crate::api::failure`), `None` where it named none Aperio can keep.
    #[error("todoist is busy (http-429)")]
    Busy {
        retry_after: Option<std::time::Duration>,
    },

    /// Todoist holds another version of the task by now than the one a save
    /// was made from. Nothing was sent.
    #[error("the task was changed since it was read")]
    Outdated,

    #[error("malformed response: {0}")]
    Protocol(String),

    #[error("invalid configuration: {0}")]
    Config(String),

    /// A save of several requests failed after an earlier one had landed
    /// (decision 277): the change stands in part. `step` names the request
    /// that failed, a word for the log; `cause` is why. Mapped through
    /// [`cal_core::Error::after_landed`], never to a refusal.
    #[error("the change was saved in part, the {step} step failed: {cause}")]
    PartlySaved {
        step: &'static str,
        cause: Box<TodoistError>,
    },
}

pub type TodoistResult<T> = std::result::Result<T, TodoistError>;

impl TodoistError {
    /// This error, met by the `step` of a save after an earlier step landed.
    pub(crate) fn after_landed(self, step: &'static str) -> Self {
        TodoistError::PartlySaved {
            step,
            cause: Box::new(self),
        }
    }
}

impl From<reqwest::Error> for TodoistError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_connect() {
            TodoistError::Unreached(err.to_string())
        } else {
            TodoistError::Network(err.to_string())
        }
    }
}

impl From<serde_json::Error> for TodoistError {
    fn from(err: serde_json::Error) -> Self {
        TodoistError::Protocol(format!("json: {err}"))
    }
}
