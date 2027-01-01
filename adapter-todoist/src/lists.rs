//! Todoist's projects and their sections, and who shares them.
//!
//! A project is a list of Aperio's. Projects nest, and a section groups the tasks of one.
//!
//! Sharing knows no rights. Somebody is invited by mail address and belongs to the project once
//! they accept, so a share is named by its address, which is also what takes it back.

use std::collections::HashMap;

use cal_core::{ContainerColor, Section, TaskList, TaskListShare, TaskUser};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;

use crate::api::{in_path, TodoistClient};
use crate::commands::{run_one, Command};
use crate::error::{TodoistError, TodoistResult};

pub async fn list_task_lists(client: &TodoistClient) -> TodoistResult<Vec<TaskList>> {
    let projects: Vec<Project> = client.get_all("/projects", &[]).await?;
    let projects = projects.into_iter();
    let there = projects.filter(|it| !it.is_archived && !it.is_deleted);
    Ok(there.map(task_list).collect())
}

pub async fn create_task_list(
    client: &TodoistClient,
    name: &str,
    parent_id: Option<&str>,
) -> TodoistResult<TaskList> {
    let mut project = json!({ "name": name });
    if let Some(parent) = parent_id.filter(|it| !it.is_empty()) {
        project["parent_id"] = json!(parent);
    }
    Ok(task_list(client.post_json("/projects", &project).await?))
}

pub async fn rename_task_list(
    client: &TodoistClient,
    list_id: &str,
    new_name: &str,
) -> TodoistResult<()> {
    let path = format!("/projects/{}", in_path(list_id));
    let _: Value = client
        .post_json(&path, &json!({ "name": new_name }))
        .await?;
    Ok(())
}

/// Deletes a project, with its tasks and the projects below it.
pub async fn delete_task_list(client: &TodoistClient, list_id: &str) -> TodoistResult<()> {
    let path = format!("/projects/{}", in_path(list_id));
    client.delete(&path).await
}

/// The sections of a project, in its order.
pub async fn list_sections(client: &TodoistClient, list_id: &str) -> TodoistResult<Vec<Section>> {
    let rows: Vec<SectionRow> = client
        .get_all("/sections", &[("project_id", list_id)])
        .await?;
    let rows = rows.into_iter();
    let mut rows: Vec<_> = rows
        .filter(|it| !it.is_archived && !it.is_deleted)
        .collect();
    // The key is a text that sorts. A section without one stands behind the others.
    rows.sort_by(|a, b| {
        let key = |it: &SectionRow| (it.order_key.is_none(), it.order_key.clone());
        key(a).cmp(&key(b))
    });
    let sections = (0..).zip(rows);
    Ok(sections
        .map(|(at, row)| section(row, list_id, at))
        .collect())
}

/// Makes a section, which stands below the others.
pub async fn create_section(
    client: &TodoistClient,
    list_id: &str,
    name: &str,
) -> TodoistResult<Section> {
    let above = list_sections(client, list_id).await?.len();
    let made = json!({ "project_id": list_id, "name": name });
    let made = client.post_json("/sections", &made).await?;
    Ok(section(
        made,
        list_id,
        u32::try_from(above).unwrap_or(u32::MAX),
    ))
}

pub async fn update_section(
    client: &TodoistClient,
    list_id: &str,
    section_id: &str,
    new_name: &str,
) -> TodoistResult<Section> {
    let all = list_sections(client, list_id).await?;
    let stands = all.iter().find(|it| it.id == section_id);
    let order = stands.map_or(0, |it| it.order);
    let path = format!("/sections/{}", in_path(section_id));
    let renamed = client
        .post_json(&path, &json!({ "name": new_name }))
        .await?;
    Ok(section(renamed, list_id, order))
}

/// Deletes a section, and its tasks with it (`deletes_tasks_with_section` in the manifest).
pub async fn delete_section(client: &TodoistClient, section_id: &str) -> TodoistResult<()> {
    let path = format!("/sections/{}", in_path(section_id));
    client.delete(&path).await
}

/// Who can be given a task of this project. Nobody, where it cannot be shared; any other failure
/// is an error, for the editor says that there is nobody.
pub async fn list_task_list_members(
    client: &TodoistClient,
    list_id: &str,
) -> TodoistResult<Vec<TaskUser>> {
    let path = format!("/projects/{}/collaborators", in_path(list_id));
    match client.get_all::<Person>(&path, &[]).await {
        Ok(people) => Ok(people.into_iter().map(Person::user).collect()),
        Err(TodoistError::Http { status: 403, .. }) => Ok(Vec::new()),
        Err(err) => {
            warn!(%err, "todoist could not list a project's collaborators");
            Err(err)
        }
    }
}

/// Whose account this is.
pub async fn current_user(client: &TodoistClient) -> TodoistResult<TaskUser> {
    let me: Person = client.get_json("/user", &[]).await?;
    Ok(me.user())
}

/// Who shares this project, those among them who have not accepted yet.
pub async fn list_task_list_shares(
    client: &TodoistClient,
    list_id: &str,
) -> TodoistResult<Vec<TaskListShare>> {
    #[derive(Deserialize)]
    struct Shares {
        #[serde(default)]
        collaborators: Vec<Person>,
        #[serde(default)]
        collaborator_states: Vec<Share>,
    }
    #[derive(Deserialize)]
    struct Share {
        project_id: String,
        user_id: String,
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        is_deleted: bool,
    }
    let asked = r#"["collaborators","collaborator_states"]"#;
    let asked = [("sync_token", "*"), ("resource_types", asked)];
    let all: Shares = client.sync(&asked).await?;
    let people = all.collaborators.into_iter().map(|it| (it.id.clone(), it));
    let mut people: HashMap<String, Person> = people.collect();
    let states = all.collaborator_states.into_iter();
    // Of one who left, the state stays.
    let is_there = |it: &Share| {
        let state = it.state.as_deref().unwrap_or("active");
        !it.is_deleted && matches!(state, "active" | "invited")
    };
    let shares = states.filter(|it| it.project_id == list_id && is_there(it));
    let shares = shares.map(|share| {
        let known = people.remove(&share.user_id);
        let person = known.unwrap_or_else(|| Person::unknown(share.user_id));
        let user = person.user();
        TaskListShare {
            user: TaskUser {
                // What takes the share back.
                id: user.email.clone().unwrap_or(user.id),
                ..user
            },
            right: None,
            pending: share.state.as_deref() == Some("invited"),
        }
    });
    Ok(shares.collect())
}

/// Invites somebody by mail address.
pub async fn add_task_list_member(
    client: &TodoistClient,
    list_id: &str,
    email: &str,
) -> TodoistResult<()> {
    let args = json!({ "project_id": list_id, "email": email });
    run_one(client, Command::new("share_project", args, "share")).await
}

/// Takes a share or an invitation back.
pub async fn remove_task_list_member(
    client: &TodoistClient,
    list_id: &str,
    email: &str,
) -> TodoistResult<()> {
    let args = json!({ "project_id": list_id, "email": email });
    run_one(client, Command::new("delete_collaborator", args, "share")).await
}

#[derive(Debug, Deserialize)]
struct Project {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    is_archived: bool,
    #[serde(default)]
    is_deleted: bool,
    /// Beyond what the user's plan allows: Todoist shows it and lets nobody change it.
    #[serde(default)]
    is_frozen: bool,
}

#[derive(Debug, Deserialize)]
struct SectionRow {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    order_key: Option<String>,
    #[serde(default)]
    is_archived: bool,
    #[serde(default)]
    is_deleted: bool,
}

/// Somebody, as a project's collaborator (`name`), or from `/sync` and as the account itself
/// (`full_name`).
#[derive(Debug, Deserialize)]
struct Person {
    id: String,
    #[serde(default, alias = "full_name")]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

impl Person {
    fn unknown(id: String) -> Self {
        Self {
            id,
            name: None,
            email: None,
        }
    }

    fn user(self) -> TaskUser {
        let said = |it: Option<String>| it.filter(|it| !it.trim().is_empty());
        let email = said(self.email);
        let name = said(self.name).or_else(|| email.clone());
        TaskUser {
            name: name.unwrap_or_else(|| format!("User {}", self.id)),
            id: self.id,
            email,
        }
    }
}

fn task_list(project: Project) -> TaskList {
    let color = project.color.as_deref().and_then(hex_of);
    TaskList {
        color_label: None,
        id: project.id,
        name: project.name,
        color: color.map(|hex| ContainerColor::native(hex.to_owned())),
        default_sound: None,
        embedded_in_calendar: None,
        parent_id: project.parent_id.filter(|it| !it.is_empty()),
        read_only: project.is_frozen,
    }
}

fn section(row: SectionRow, list_id: &str, order: u32) -> Section {
    Section {
        id: row.id,
        list_id: list_id.to_owned(),
        name: row.name,
        // Todoist's have none.
        color_label: None,
        order,
    }
}

/// The colour Todoist shows for one of its names. None for a name nobody here knows: the list
/// then gets a colour of Aperio's.
fn hex_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "berry_red" => "#b8255f",
        "red" => "#dc4c3e",
        "orange" => "#c77100",
        "yellow" => "#b29104",
        "olive_green" => "#949c31",
        "lime_green" => "#65a33a",
        "green" => "#369307",
        "mint_green" => "#42a393",
        "teal" => "#148fad",
        "sky_blue" => "#319dc0",
        "light_blue" => "#6988a4",
        "blue" => "#4180ff",
        "grape" => "#692ec2",
        "violet" => "#ca3fee",
        "lavender" => "#a4698c",
        "magenta" => "#e05095",
        "salmon" => "#c9766f",
        "charcoal" => "#808080",
        "grey" => "#999999",
        "taupe" => "#8f7a69",
        _ => return None,
    })
}

#[cfg(test)]
#[path = "lists_tests.rs"]
mod tests;
