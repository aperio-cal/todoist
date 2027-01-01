//! Todoist tasks adapter.
//!
//! Todoist is hosted in one place, and an account of it is a personal API token the user finds
//! in Todoist's settings under Integrations → Developer. It stands until it is revoked, so there
//! is no sign-in and no address to set up. Everything goes through Todoist's API v1: what is
//! read and the projects' own changes through its REST paths, and the changes of tasks and
//! shares as commands of `/sync` ([`commands`]), several with one request.
//!
//! What Aperio and Todoist say differently stands at [`tasks`] and [`lists`].

pub mod api;
pub mod commands;
pub mod error;
pub mod lists;
pub mod tasks;

#[cfg(test)]
mod fake;

use std::time::Duration;

use async_trait::async_trait;
use cal_core::{
    Error as CoreError, ItemRef, MemberRight, NewTask, Result as CoreResult, Section, Task,
    TaskList, TaskListShare, TaskUser, TasksFeature,
};

pub use api::TodoistClient;
pub use error::{TodoistError, TodoistResult};

#[derive(Debug)]
pub struct TodoistAdapter {
    client: TodoistClient,
}

impl TodoistAdapter {
    /// Build the adapter against the production Todoist API.
    /// `token` is the API token from the user's developer settings.
    pub fn new(token: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        Self {
            client: TodoistClient::new(token, http),
        }
    }
}

#[async_trait]
impl TasksFeature for TodoistAdapter {
    async fn list_task_lists(&self) -> CoreResult<Vec<TaskList>> {
        lists::list_task_lists(&self.client)
            .await
            .map_err(to_core_error)
    }

    async fn get_tasks(&self, list_id: &str) -> CoreResult<Vec<Task>> {
        tasks::get_tasks(&self.client, list_id)
            .await
            .map_err(to_core_error)
    }

    async fn list_sections(&self, list_id: &str) -> CoreResult<Vec<Section>> {
        lists::list_sections(&self.client, list_id)
            .await
            .map_err(to_core_error)
    }

    /// The project's collaborators: who a task of it can be assigned to.
    async fn list_task_list_members(&self, list_id: &str) -> CoreResult<Vec<TaskUser>> {
        lists::list_task_list_members(&self.client, list_id)
            .await
            .map_err(to_core_error)
    }

    /// Whose account this is: the one "assigned to me" means (DESIGN §9.7).
    async fn current_user(&self) -> CoreResult<Option<TaskUser>> {
        let me = lists::current_user(&self.client).await;
        me.map(Some).map_err(to_core_error)
    }

    /// Who shares a project, and who is invited. There is no searching for
    /// people (they are invited by mail address) and no right to set.
    async fn list_task_list_shares(&self, list_id: &str) -> CoreResult<Vec<TaskListShare>> {
        lists::list_task_list_shares(&self.client, list_id)
            .await
            .map_err(to_core_error)
    }

    /// Invites somebody by mail address. Todoist gives no rights to choose
    /// from, so there is none to say.
    async fn add_task_list_member(
        &self,
        list_id: &str,
        member_ref: &str,
        _right: Option<MemberRight>,
    ) -> CoreResult<()> {
        lists::add_task_list_member(&self.client, list_id, member_ref)
            .await
            .map_err(to_write_error)
    }

    /// Takes a share or an invitation back. `member_ref` is the mail address.
    async fn remove_task_list_member(&self, list_id: &str, member_ref: &str) -> CoreResult<()> {
        lists::remove_task_list_member(&self.client, list_id, member_ref)
            .await
            .map_err(to_write_error)
    }

    async fn create_task(&self, list_id: &str, task: NewTask) -> CoreResult<Task> {
        tasks::create_task(&self.client, list_id, task)
            .await
            .map_err(to_write_error)
    }

    async fn update_task(&self, task: Task) -> CoreResult<Task> {
        tasks::update_task(&self.client, &task)
            .await
            .map_err(to_write_error)
    }

    async fn delete_task(&self, task: &ItemRef) -> CoreResult<()> {
        tasks::delete_task(&self.client, &task.id)
            .await
            .map_err(to_write_error)
    }

    async fn rename_task_list(&self, list_id: &str, new_name: &str) -> CoreResult<()> {
        lists::rename_task_list(&self.client, list_id, new_name)
            .await
            .map_err(to_write_error)
    }

    async fn create_task_list(&self, name: &str, parent_id: Option<&str>) -> CoreResult<TaskList> {
        lists::create_task_list(&self.client, name, parent_id)
            .await
            .map_err(to_write_error)
    }

    async fn delete_task_list(&self, list_id: &str) -> CoreResult<()> {
        lists::delete_task_list(&self.client, list_id)
            .await
            .map_err(to_write_error)
    }

    async fn create_section(&self, list_id: &str, name: &str) -> CoreResult<Section> {
        lists::create_section(&self.client, list_id, name)
            .await
            .map_err(to_write_error)
    }

    async fn update_section(
        &self,
        list_id: &str,
        section_id: &str,
        new_name: &str,
    ) -> CoreResult<Section> {
        lists::update_section(&self.client, list_id, section_id, new_name)
            .await
            .map_err(to_write_error)
    }

    async fn delete_section(&self, _list_id: &str, section_id: &str) -> CoreResult<()> {
        lists::delete_section(&self.client, section_id)
            .await
            .map_err(to_write_error)
    }
}

/// [`to_core_error`] for a write. A status with which Todoist turned the write
/// down whole is its refusal, with its reason ([`CoreError::turned_down`]): no
/// rights (403) is no sign-in that failed.
pub(crate) fn to_write_error(err: TodoistError) -> CoreError {
    if let TodoistError::Http { status, message } = &err {
        if let Some(refused) = CoreError::turned_down(*status, message) {
            tracing::warn!(status, %message, "Todoist refused the write");
            return refused;
        }
    }
    to_core_error(err)
}

/// The core's error for a read's failure, and for a write's that Todoist did
/// not turn down whole ([`to_write_error`]).
pub(crate) fn to_core_error(err: TodoistError) -> CoreError {
    use TodoistError::*;
    match err {
        // Throttling: nothing was done, try later (decision 270), with the
        // wait Todoist named (§9.4.5a).
        Busy { retry_after } => {
            tracing::debug!(?retry_after, "todoist is busy");
            CoreError::provider_busy_waiting(
                cal_core::BusyDetail::TooManyRequests,
                cal_core::BusyReach::Account,
                retry_after,
            )
        }
        Network(m) => CoreError::Network(m),
        Unreached(m) => CoreError::unreached(m),
        // A later step failed after an earlier one landed (decision 277):
        // never a refusal, by the core's rule.
        Outdated => CoreError::Conflict("the task was changed in Todoist since".into()),
        PartlySaved { step, cause } => {
            tracing::debug!(step, %cause, "todoist saved the change in part");
            to_write_error(*cause).after_landed(step)
        }
        Http { status, message } => match status {
            401 | 403 => CoreError::Authentication(message),
            404 => CoreError::NotFound(message),
            409 | 412 => CoreError::Conflict(message),
            _ => CoreError::Protocol(format!("Todoist HTTP {status}: {message}")),
        },
        Protocol(m) => CoreError::Protocol(m),
        Config(m) => CoreError::InvalidInput(m),
    }
}
