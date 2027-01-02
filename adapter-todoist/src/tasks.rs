//! Todoist's tasks.
//!
//! What Aperio and Todoist say differently:
//!
//! - **Status.** A Todoist task is done or not. One that repeats is never done: checking it off
//!   moves it to its next date. In progress and cancelled stand as open.
//! - **Date.** `due` is a day, a day with a time that is the same everywhere, or an instant shown
//!   in a zone. Aperio's tasks have no zone, so an instant is read on this device's clock. Its
//!   own times are written as the same everywhere, and a task that has a zone keeps it.
//! - **Repeating.** The rule is a sentence (`every other monday`), which Aperio neither reads nor
//!   loses: a new date goes along with it. A rule of Aperio's stands in the block behind the
//!   description ([`cal_core::extras`]), with what else Todoist has no field for.
//! - **Length.** Aperio holds the end of a planned block and Todoist how long it is, in minutes.
//!   One of several days is left as it is.
//! - **Priority.** Todoist's four, where 4 is the highest, are Aperio's three: 1 and 2 are low.
//! - **Deadline.** A day without a time.
//!
//! Reminders and labels stay with each side.
//!
//! A save reads the task first and sends what differs, all with one request
//! ([`crate::commands`]). Then it reads the task again: what Todoist has now, and the version the
//! next save starts from.

use std::collections::{HashMap, HashSet};

use cal_core::{
    LeftOut, NewTask, Task, TaskPart, TaskPriority, TaskRecurrence, TaskStatus, TaskUser,
    UnreadRepeat, WallPolicy, Zone, PARENT_STEP, SECTION_STEP, STATUS_STEP,
};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use ical_mapping::zone_definitions::device_zone;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tracing::warn;
use uuid::Uuid;

use crate::api::{in_path, TodoistClient};
use crate::commands::{run, run_one, Command};
use crate::error::{TodoistError, TodoistResult};
use crate::lists::list_task_list_members;

/// For how many days a completed task is still read. Todoist keeps them apart and gives out no
/// more than three months of them at once.
const COMPLETED_DAYS: i64 = 30;

/// What a save is without where neither the status nor the place failed: a word for the log.
const FIELDS_STEP: &str = "fields";

/// The tasks of a project, those completed lately among them.
pub async fn get_tasks(client: &TodoistClient, list_id: &str) -> TodoistResult<Vec<Task>> {
    let open = client.get_all("/tasks", &[("project_id", list_id)]).await?;
    // After the open ones: what is checked off in between is in both then, and not in neither.
    let completed = completed(client, list_id).await?;
    let done: HashSet<&str> = completed.iter().map(|it| &*it.id).collect();
    let mut rows: Vec<Row> = open;
    // One that repeats goes on, whatever turn of it is completed.
    rows.retain(|it| it.goes_on() || !done.contains(&*it.id));
    let open: HashSet<String> = rows.iter().map(|it| it.id.clone()).collect();
    rows.extend(completed.into_iter().filter(|it| !open.contains(&it.id)));
    let zone = here();
    let rows = rows.into_iter().filter(|it| !it.is_deleted);
    let mut tasks: Vec<Task> = rows.map(|it| task(it, list_id, zone)).collect();
    name_assignees(client, list_id, &mut tasks).await;
    Ok(tasks)
}

/// What was completed lately in a project. Where Todoist does not tell, the open tasks are still
/// worth having.
async fn completed(client: &TodoistClient, list_id: &str) -> TodoistResult<Vec<Row>> {
    let now = Utc::now();
    let day = |days| (now + Duration::days(days)).format("%Y-%m-%dT%H:%M:%SZ");
    let (since, until) = (day(-COMPLETED_DAYS).to_string(), day(1).to_string());
    let asked = [
        ("project_id", list_id),
        ("since", &since),
        ("until", &until),
    ];
    let path = "/tasks/completed/by_completion_date";
    match client.get_all::<Row>(path, &asked).await {
        Ok(mut rows) => {
            rows.iter_mut().for_each(|it| it.checked = true);
            Ok(rows)
        }
        Err(err) if is_final(&err) => {
            warn!(%err, "todoist does not tell the completed tasks");
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

/// Whether asking again brings the same: a refusal, or an answer that does not read.
fn is_final(err: &TodoistError) -> bool {
    match err {
        TodoistError::Http { status, .. } => (400..500).contains(status),
        err => matches!(err, TodoistError::Protocol(_)),
    }
}

/// A task names who it is assigned to by id alone. Their names are the project's collaborators',
/// read only where somebody is; without them the id stands for the name.
async fn name_assignees(client: &TodoistClient, list_id: &str, tasks: &mut [Task]) {
    if tasks.iter().all(|it| it.assignees.is_empty()) {
        return;
    }
    let Ok(members) = list_task_list_members(client, list_id).await else {
        return;
    };
    let members: HashMap<&str, &TaskUser> = members.iter().map(|it| (&*it.id, it)).collect();
    for assignee in tasks.iter_mut().flat_map(|it| &mut it.assignees) {
        if let Some(member) = members.get(&*assignee.id) {
            *assignee = (*member).clone();
        }
    }
}

pub async fn create_task(
    client: &TodoistClient,
    list_id: &str,
    new: NewTask,
) -> TodoistResult<Task> {
    create_in(client, list_id, new, here()).await
}

async fn create_in(
    client: &TodoistClient,
    list_id: &str,
    new: NewTask,
    zone: Zone,
) -> TodoistResult<Task> {
    let key = new.key.clone();
    let key = key.unwrap_or_else(|| Uuid::new_v4().to_string());
    let wanted = Wanted::of_new(&new);
    let mut row = Row {
        priority: priority_number(wanted.priority),
        added_at: Some(Utc::now().to_rfc3339()),
        ..Row::default()
    };
    let mut args = wanted.changes(&mut row, zone);
    args.insert("priority".into(), json!(row.priority));
    row.parent_id = given(&new.parent_id);
    row.section_id = given(&new.section_id);
    args.insert("project_id".into(), json!(list_id));
    // A subtask is where its parent is.
    if let Some(parent) = &row.parent_id {
        args.insert("parent_id".into(), json!(parent));
    } else if let Some(section) = &row.section_id {
        args.insert("section_id".into(), json!(section));
    }
    let is_done = new.status == TaskStatus::Completed;
    let mut commands = vec![Command::making(
        "item_add",
        args.into(),
        FIELDS_STEP,
        key.clone(),
    )];
    if is_done {
        let of = json!({ "id": key });
        commands.push(Command::new("item_close", of, STATUS_STEP).after(&key));
    }
    let answer = run(client, &commands).await?;
    let made = answer.id_of(&key);
    let failure = answer.failure();
    let (row, left_out) = match (made, failure) {
        (Some(id), None) => {
            row.complete(is_done);
            (now(client, Row { id, ..row }, None).await, Vec::new())
        }
        // Open, and said to be so: the copy of a moved task stands, and its original may go.
        (Some(id), Some(TodoistError::PartlySaved { cause, .. })) if new.keep_what_landed => {
            let why = crate::to_write_error(*cause);
            let without = LeftOut::new(TaskPart::Status, &why);
            (Row { id, ..row }, vec![without])
        }
        (_, Some(failure)) => return Err(failure),
        (None, None) => return Err(TodoistError::Protocol("a new task without an id".into())),
    };
    Ok(Task {
        left_out,
        assignees: new.assignees.into_iter().filter(is_named).take(1).collect(),
        ..task(row, list_id, zone)
    })
}

/// Writes what `task` says otherwise than Todoist does. Turned down where Todoist holds another
/// version by now than the one `task` was made from.
pub async fn update_task(client: &TodoistClient, task: &Task) -> TodoistResult<Task> {
    update_in(client, task, here()).await
}

async fn update_in(client: &TodoistClient, said: &Task, zone: Zone) -> TodoistResult<Task> {
    let mut row = find(client, said).await?;
    let is_done = said.status == TaskStatus::Completed;
    let has = version(&row, zone);
    if said.etag.is_some() && has.is_some() && said.etag != has {
        // The turn to check off may be over already. Laid over the next one, it would take that
        // too.
        if !(is_done && turn_is_over(client, said, &row).await?) {
            return Err(TodoistError::Outdated);
        }
        let in_way = way(&row, said).is_some();
        let stands = task(row, &said.list_id, zone);
        let undated = |it: &Task| Wanted {
            date: None,
            ..Wanted::of(it)
        };
        // What else was to be saved did not arrive.
        if in_way || undated(said) != undated(&stands) {
            return Err(TodoistError::Outdated);
        }
        let mut stands = [stands];
        name_assignees(client, &said.list_id, &mut stands).await;
        let [stands] = stands;
        return Ok(stands);
    }
    let of = |more: Value| {
        let mut args = json!({ "id": said.id });
        if let (Some(args), Value::Object(more)) = (args.as_object_mut(), more) {
            args.extend(more);
        }
        args
    };
    let mut commands = Vec::new();
    if row.checked && !is_done {
        commands.push(Command::new("item_uncomplete", of(json!({})), STATUS_STEP));
    }
    let changes = Wanted::of(said).changes(&mut row, zone);
    if !changes.is_empty() {
        commands.push(Command::new("item_update", of(changes.into()), FIELDS_STEP));
    }
    if let Some((to, step)) = way(&row, said) {
        commands.push(Command::new("item_move", of(to), step));
    }
    if is_done && !row.checked {
        commands.push(Command::new("item_close", of(json!({})), STATUS_STEP));
    }
    if !commands.is_empty() {
        if let Some(failure) = run(client, &commands).await?.failure() {
            return Err(failure);
        }
        row.parent_id = given(&said.parent_id);
        row.section_id = given(&said.section_id);
        row.complete(is_done);
        let before = row.updated_at.take();
        row = now(client, row, before).await;
    }
    let mut saved = task(row, &said.list_id, zone);
    // In progress and cancelled are open there.
    if saved.status == TaskStatus::Open && !is_done {
        saved.status = said.status;
    }
    let known = said.assignees.iter().filter(|it| is_named(it));
    let known: HashMap<&str, &TaskUser> = known.map(|it| (&*it.id, it)).collect();
    for assignee in &mut saved.assignees {
        if let Some(known) = known.get(&*assignee.id) {
            *assignee = (*known).clone();
        }
    }
    Ok(saved)
}

/// Whether the turn `said` shows of a repeating task was completed since it was read. A later day
/// alone does not tell: it may have been put off.
async fn turn_is_over(client: &TodoistClient, said: &Task, row: &Row) -> TodoistResult<bool> {
    let read_at = said.etag.as_deref().and_then(|it| it.split(' ').next());
    let Some(read_at) = read_at.and_then(instant).filter(|_| row.goes_on()) else {
        return Ok(false);
    };
    let completed = completed(client, &said.list_id).await?;
    let mut turns = completed.iter().filter(|it| it.id == said.id);
    Ok(turns.any(|it| {
        let at = it.completed_at.as_deref().and_then(instant);
        at.is_some_and(|at| at > read_at)
    }))
}

fn instant(said: &str) -> Option<DateTime<Utc>> {
    let at = DateTime::parse_from_rfc3339(said).ok()?;
    Some(at.to_utc())
}

/// The task as Todoist has it after a save that made it `saved` from the version `before`: one
/// that repeats is on its next turn. `saved` itself, without a version, where Todoist does not
/// tell, or does not know of the save yet.
async fn now(client: &TodoistClient, saved: Row, before: Option<String>) -> Row {
    // What is completed it does not find by id.
    if saved.checked && !saved.goes_on() {
        return saved;
    }
    let path = format!("/tasks/{}", in_path(&saved.id));
    match client.get_json::<Row>(&path, &[]).await {
        Ok(row) if row.updated_at.is_some() && row.updated_at != before => row,
        Ok(_) => saved,
        Err(err) => {
            warn!(%err, "todoist does not tell a task that was just saved");
            saved
        }
    }
}

/// The version of a task. Its date is read on this device's clock, so on another one the task
/// says something else.
fn version(row: &Row, zone: Zone) -> Option<String> {
    let said = row.updated_at.as_deref()?;
    // One instant has several spellings.
    let at = instant(said).map_or_else(|| said.to_owned(), |it| it.to_rfc3339());
    let is_instant = row.due.as_ref().is_some_and(Due::is_instant);
    Some(match is_instant {
        true => format!("{at} {}", zone.name()),
        false => at,
    })
}

/// The task as Todoist has it. A completed one is not among those it finds by id.
async fn find(client: &TodoistClient, said: &Task) -> TodoistResult<Row> {
    let path = format!("/tasks/{}", in_path(&said.id));
    let found = client.get_json(&path, &[]).await;
    if !matches!(&found, Err(TodoistError::Http { status: 404, .. })) {
        return found;
    }
    let completed = completed(client, &said.list_id).await?;
    let completed = completed.into_iter().find(|it| it.id == said.id);
    completed.map_or(found, Ok)
}

/// Where the task goes, if it is not there: below another task, into a section, or out of either.
/// A subtask is where its parent is, so its own section says nothing.
fn way(row: &Row, said: &Task) -> Option<(Value, &'static str)> {
    let (parent, section) = (given(&said.parent_id), given(&said.section_id));
    let is_below = given(&row.parent_id);
    let step = match is_below == parent {
        true => SECTION_STEP,
        false => PARENT_STEP,
    };
    if is_below == parent && (parent.is_some() || given(&row.section_id) == section) {
        return None;
    }
    let to = match (parent, section) {
        (Some(parent), _) => json!({ "parent_id": parent }),
        (None, Some(section)) => json!({ "section_id": section }),
        (None, None) => json!({ "project_id": said.list_id }),
    };
    Some((to, step))
}

/// Deletes a task, and its subtasks with it.
pub async fn delete_task(client: &TodoistClient, task_id: &str) -> TodoistResult<()> {
    let command = Command::new("item_delete", json!({ "id": task_id }), FIELDS_STEP);
    run_one(client, command).await
}

/// A task as Todoist says it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Row {
    id: String,
    content: String,
    description: Option<String>,
    checked: bool,
    is_deleted: bool,
    priority: i64,
    responsible_uid: Option<String>,
    due: Option<Due>,
    duration: Option<Length>,
    deadline: Option<Deadline>,
    parent_id: Option<String>,
    section_id: Option<String>,
    added_at: Option<String>,
    completed_at: Option<String>,
    updated_at: Option<String>,
}

impl Row {
    /// Whether another turn comes after this one.
    fn goes_on(&self) -> bool {
        self.due.as_ref().is_some_and(|it| it.is_recurring)
    }

    fn complete(&mut self, is_done: bool) {
        let at = self.completed_at.take().filter(|_| self.checked);
        self.completed_at = is_done.then(|| at.unwrap_or_else(|| Utc::now().to_rfc3339()));
        self.checked = is_done;
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Due {
    /// `2026-05-22`, `2026-05-22T09:30:00` wherever one is, or `2026-05-22T07:30:00Z` in `timezone`.
    date: String,
    timezone: Option<String>,
    /// What the user typed. The rule, where the task repeats.
    string: Option<String>,
    lang: Option<String>,
    is_recurring: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct Length {
    amount: i64,
    /// `minute` or `day`.
    unit: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Deadline {
    date: String,
}

/// What Aperio says of a task as far as Todoist has a field for it. Made from a row too, so that
/// both can be compared.
#[derive(Debug, PartialEq)]
struct Wanted {
    title: String,
    /// With the block for what has no field of its own.
    description: String,
    priority: TaskPriority,
    assignee: Option<String>,
    date: Option<NaiveDate>,
    time: Option<NaiveTime>,
    minutes: Option<i64>,
    deadline: Option<NaiveDate>,
}

impl Wanted {
    fn of(task: &Task) -> Self {
        Self::of_new(&NewTask::copy_of(task))
    }

    fn of_new(task: &NewTask) -> Self {
        let recurrence = task.recurrence.as_ref();
        say_what_is_left_out(recurrence, !task.reminders.is_empty(), &task.assignees);
        let extras = cal_core::extras_for_task(
            recurrence,
            task.resurface_date,
            task.series_id.as_deref(),
            task.effort,
            task.deadline_reminder_days,
            task.moved_from,
        );
        let description = cal_core::extras::embed(task.description.as_deref(), &extras);
        let time = task
            .scheduled_time
            .filter(|_| task.scheduled_date.is_some());
        let length = time.zip(task.scheduled_end_time);
        let minutes = length.map(|(start, end)| (end - start).num_minutes());
        let assignee = task.assignees.iter().find(|it| is_named(it));
        Self {
            title: task.title.clone(),
            description: description.unwrap_or_default(),
            priority: task.priority,
            assignee: assignee.map(|it| it.id.clone()),
            date: task.scheduled_date,
            time,
            minutes: minutes.filter(|it| *it > 0),
            deadline: task.deadline_date,
        }
    }

    /// Lays this over `row` and answers the fields that go to Todoist. What the row says already
    /// is not among them, so what Aperio does not show of it stays: a fourth priority, the
    /// sentence of a date, a length in days.
    fn changes(&self, row: &mut Row, zone: Zone) -> Map<String, Value> {
        let has = Self::of(&task(row.clone(), "", zone));
        let mut changes = Map::new();
        let mut say = |field: &str, value: Value| {
            changes.insert(field.to_owned(), value);
        };
        if self.title != has.title {
            row.content = self.title.clone();
            say("content", json!(row.content));
        }
        if self.description != has.description {
            row.description = Some(self.description.clone());
            say("description", json!(row.description));
        }
        if self.priority != has.priority {
            row.priority = priority_number(self.priority);
            say("priority", json!(row.priority));
        }
        if self.assignee != has.assignee {
            row.responsible_uid = self.assignee.clone();
            say("responsible_uid", json!(row.responsible_uid));
        }
        if (self.date, self.time) != (has.date, has.time) {
            row.due = self.date.map(|it| due(it, self.time, row.due.take(), zone));
            say("due", row.due.as_ref().map_or(Value::Null, Due::said));
        }
        // With its date goes how long it lasts.
        let is_over = has.date.is_some() && self.date.is_none() && row.duration.is_some();
        if self.minutes != has.minutes || is_over {
            let unit = "minute".to_owned();
            row.duration = self.minutes.map(|amount| Length { amount, unit });
            let length = self.minutes;
            let length = length.map(|it| json!({ "amount": it, "unit": "minute" }));
            say("duration", length.unwrap_or_default());
        }
        if self.deadline != has.deadline {
            let date = self.deadline.map(|it| it.to_string());
            let deadline = date.clone().map(|it| json!({ "date": it }));
            say("deadline", deadline.unwrap_or_default());
            row.deadline = date.map(|date| Deadline { date });
        }
        changes
    }
}

impl Due {
    /// Whether the date is an instant, shown in `timezone`.
    fn is_instant(&self) -> bool {
        self.date.ends_with('Z')
    }

    fn said(&self) -> Value {
        let mut said = json!({ "date": self.date });
        let more = [
            ("timezone", &self.timezone),
            ("string", &self.string),
            ("lang", &self.lang),
        ];
        for (field, value) in more {
            if let Some(value) = value {
                said[field] = json!(value);
            }
        }
        said
    }

    /// The day, and the time on the clock of `zone`.
    fn on(&self, zone: Zone) -> Option<(NaiveDate, Option<NaiveTime>)> {
        if let Ok(day) = self.date.parse() {
            return Some((day, None));
        }
        let wall = match DateTime::parse_from_rfc3339(&self.date) {
            Ok(at) => zone.wall(at.to_utc()),
            Err(_) => self.date.parse().ok()?,
        };
        Some((wall.date(), Some(wall.time())))
    }
}

/// The date for `day` and `time` in place of `old`: with its rule, where it repeats, and in its
/// zone, where it has one.
fn due(day: NaiveDate, time: Option<NaiveTime>, old: Option<Due>, zone: Zone) -> Due {
    let old = old.unwrap_or_default();
    let kept = old.clone();
    let rule = match old.is_recurring {
        true => kept,
        // The sentence says the old date.
        false => Due::default(),
    };
    let wall = time.map(|time| NaiveDateTime::new(day, time));
    let is_instant = old.is_instant();
    let old_zone = old.timezone.filter(|_| is_instant);
    let in_zone = wall.zip(old_zone).and_then(|(wall, name)| {
        let at = zone.to_utc(wall, WallPolicy::Rfc5545)?;
        Some((at, name))
    });
    let (date, timezone) = match (in_zone, wall) {
        (Some((at, name)), _) => (at.format("%Y-%m-%dT%H:%M:%SZ").to_string(), Some(name)),
        (None, Some(wall)) => (wall.format("%Y-%m-%dT%H:%M:%S").to_string(), None),
        (None, None) => (day.to_string(), None),
    };
    Due {
        date,
        timezone,
        ..rule
    }
}

fn task(row: Row, list_id: &str, zone: Zone) -> Task {
    let etag = version(&row, zone);
    let status = match row.checked {
        true => TaskStatus::Completed,
        false => TaskStatus::Open,
    };
    let scheduled = row.due.as_ref().and_then(|it| it.on(zone));
    let time = scheduled.and_then(|(_, time)| time);
    let minutes = row.duration.filter(|it| it.unit == "minute");
    let end = time.zip(minutes).and_then(|(start, length)| {
        let end = start + Duration::try_minutes(length.amount)?;
        // One that goes past midnight has no end on its day.
        (end > start).then_some(end)
    });
    let deadline = row.deadline.and_then(|it| it.date.parse().ok());
    let moment = |it: &Option<String>| {
        let at = DateTime::parse_from_rfc3339(it.as_deref()?).ok()?;
        Some(at.to_utc())
    };
    let created_at = moment(&row.added_at).unwrap_or_else(Utc::now);

    let (description, extras) = cal_core::extras::extract(row.description.as_deref());
    let mut recurrence = None;
    let mut resurface_date = None;
    let mut moved_from = Default::default();
    let mut series_id = None;
    let mut effort = Default::default();
    let mut deadline_reminder_days = None;
    if let Some(extras) = &extras {
        cal_core::apply_task_extras(
            extras,
            &mut recurrence,
            &mut resurface_date,
            &mut series_id,
            &mut effort,
            &mut deadline_reminder_days,
            &mut moved_from,
        );
    }
    // Todoist's rules are sentences ("every second Monday"): said as they stand there, and
    // never written.
    let due = row
        .due
        .as_ref()
        .filter(|it| it.is_recurring && recurrence.is_none());
    let unread_repeat = due.map(|it| match given(&it.string) {
        Some(text) => UnreadRepeat::Said { text },
        None => UnreadRepeat::Unsaid,
    });
    let assignee = given(&row.responsible_uid).map(|id| TaskUser {
        name: id.clone(),
        id,
        email: None,
    });
    Task {
        left_out: Vec::new(),
        pending: None,
        was: None,
        original_left_in: None,
        unread_repeat,
        id: row.id,
        list_id: list_id.to_owned(),
        title: row.content,
        description: description.filter(|it| !it.is_empty()),
        status,
        priority: match row.priority {
            4 => TaskPriority::High,
            3 => TaskPriority::Medium,
            _ => TaskPriority::Low,
        },
        effort,
        scheduled_date: scheduled.map(|(day, _)| day),
        scheduled_time: time,
        scheduled_end_time: end,
        deadline_date: deadline,
        deadline_time: None,
        deadline_reminder_days,
        recurrence,
        parent_id: given(&row.parent_id),
        section_id: given(&row.section_id),
        assignees: assignee.into_iter().collect(),
        color_label: None,
        reminders: Vec::new(),
        sound: None,
        created_at,
        updated_at: moment(&row.updated_at).unwrap_or(created_at),
        completed_at: moment(&row.completed_at),
        etag,
        resurface_date,
        moved_from,
        series_id,
    }
}

/// Todoist's number for a priority.
fn priority_number(priority: TaskPriority) -> i64 {
    match priority {
        TaskPriority::Low => 2,
        TaskPriority::Medium => 3,
        TaskPriority::High => 4,
    }
}

fn say_what_is_left_out(
    recurrence: Option<&TaskRecurrence>,
    has_reminders: bool,
    assignees: &[TaskUser],
) {
    // Whatever else a rule is, it stands in the block behind the description.
    if recurrence.is_some_and(|it| !cal_core::recurrence_needs_extras(it)) {
        warn!("todoist has no field for a task's repeat rule");
    }
    if has_reminders {
        warn!("todoist is not told a task's reminders");
    }
    if assignees.len() > 1 {
        warn!(
            count = assignees.len(),
            "a todoist task is assigned to one person: the first"
        );
    }
}

/// This device's clock.
fn here() -> Zone {
    cal_core::device_zone(device_zone())
}

fn given(id: &Option<String>) -> Option<String> {
    id.clone().filter(|it| !it.trim().is_empty())
}

fn is_named(user: &TaskUser) -> bool {
    !user.id.trim().is_empty()
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
