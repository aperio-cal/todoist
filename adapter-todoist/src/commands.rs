//! Commands of Todoist's `/sync`: one request carries out several changes, in their order.
//!
//! They are no transaction. Todoist says of each what became of it (`sync_status`), and goes on
//! behind one that failed.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::api::{body_wait, TodoistClient};
use crate::error::{TodoistError, TodoistResult};

pub struct Command {
    kind: &'static str,
    uuid: String,
    /// Whether it makes something, which the commands behind it call by its uuid.
    makes: bool,
    args: Value,
    /// What the save is without where this command fails and another one stood.
    step: &'static str,
}

impl Command {
    pub fn new(kind: &'static str, args: Value, step: &'static str) -> Self {
        Self {
            kind,
            uuid: Uuid::new_v4().to_string(),
            makes: false,
            args,
            step,
        }
    }

    /// This command, behind the one that makes `key`: sent again with that, it is the same one.
    pub fn after(mut self, key: &str) -> Self {
        if let Ok(key) = Uuid::parse_str(key) {
            self.uuid = Uuid::from_u128(!key.as_u128()).to_string();
        }
        self
    }

    /// A command that makes something, which the commands behind it and [`Answer::id_of`] call
    /// `key`. Todoist knows it by that too: sent again after an answer that was lost, it makes
    /// nothing twice, and the answer is the first one's.
    pub fn making(kind: &'static str, args: Value, step: &'static str, key: String) -> Self {
        Self {
            uuid: key,
            makes: true,
            ..Self::new(kind, args, step)
        }
    }
}

/// What became of the commands of one request.
#[derive(Debug)]
pub struct Answer {
    outcomes: Vec<(&'static str, TodoistResult<()>)>,
    ids: HashMap<String, String>,
}

impl Answer {
    /// The id of what was made as `key`.
    pub fn id_of(&self, key: &str) -> Option<String> {
        self.ids.get(key).cloned()
    }

    /// Why what the commands say is not all so. Where one of them stood, the save is made in
    /// part: without its status if that failed, for a check-off did not happen then.
    pub fn failure(self) -> Option<TodoistError> {
        let landed = self.outcomes.iter().any(|(_, outcome)| outcome.is_ok());
        let failed = self.outcomes.into_iter();
        let mut failed: Vec<_> = failed
            .filter_map(|(step, it)| Some((step, it.err()?)))
            .collect();
        if failed.is_empty() {
            return None;
        }
        let status = failed
            .iter()
            .position(|(it, _)| *it == cal_core::STATUS_STEP);
        let (step, why) = failed.swap_remove(status.filter(|_| landed).unwrap_or(0));
        Some(if landed { why.after_landed(step) } else { why })
    }
}

/// Has Todoist carry out `commands`.
pub async fn run(client: &TodoistClient, commands: &[Command]) -> TodoistResult<Answer> {
    #[derive(Deserialize)]
    struct Said {
        sync_status: HashMap<String, Value>,
        #[serde(default)]
        temp_id_mapping: HashMap<String, String>,
    }
    let told = commands.iter().map(|it| {
        let mut told = json!({ "type": it.kind, "uuid": it.uuid, "args": it.args });
        if it.makes {
            told["temp_id"] = json!(it.uuid);
        }
        told
    });
    let told = Value::Array(told.collect()).to_string();
    let mut said: Said = client.sync(&[("commands", &told)]).await?;
    let outcomes = commands.iter().map(|it| {
        let outcome = match said.sync_status.remove(&it.uuid) {
            Some(status) if status == "ok" => Ok(()),
            Some(status) => Err(refusal(it.kind, &status)),
            None => Err(TodoistError::Protocol(format!("no word on {}", it.kind))),
        };
        (it.step, outcome)
    });
    let outcomes = outcomes.collect();
    let ids = said.temp_id_mapping;
    Ok(Answer { outcomes, ids })
}

/// Carries out one command.
pub async fn run_one(client: &TodoistClient, command: Command) -> TodoistResult<()> {
    let answer = run(client, &[command]).await?;
    answer.failure().map_or(Ok(()), Err)
}

/// The error a command's `status` stands for, as an answer of its own would say it. Without a
/// status of HTTP's it is a command Todoist did not understand.
fn refusal(kind: &str, status: &Value) -> TodoistError {
    let code = status["http_code"].as_u64();
    let code = code.and_then(|it| u16::try_from(it).ok());
    let is_missing = status["error_tag"]
        .as_str()
        .is_some_and(|it| it.ends_with("_NOT_FOUND"));
    let why = status["error"].as_str().map(str::to_owned);
    let code = code.or_else(|| why.as_ref().map(|_| 400));
    let message = why.unwrap_or_else(|| format!("{kind} failed: {status}"));
    match code {
        Some(429) => TodoistError::Busy {
            retry_after: body_wait(status),
        },
        _ if is_missing => TodoistError::Http {
            status: 404,
            message,
        },
        Some(status) => TodoistError::Http { status, message },
        None => TodoistError::Protocol(message),
    }
}
