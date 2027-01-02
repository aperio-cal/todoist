use cal_core::{Error as CoreError, MovedFrom, TaskEffort};
use serde_json::json;

use super::*;
use crate::fake::{page, Fake, MADE};
use crate::{to_core_error, to_write_error};

fn berlin() -> Zone {
    cal_core::device_zone(Some("Europe/Berlin"))
}

fn day(date: &str) -> NaiveDate {
    date.parse().unwrap()
}

fn time(time: &str) -> NaiveTime {
    time.parse().unwrap()
}

/// A row with what every one has, and `more`.
fn row(more: Value) -> Value {
    let mut row = json!({
        "id": "T1", "project_id": "P1", "content": "Bread", "description": "", "checked": false,
        "is_deleted": false, "priority": 1, "responsible_uid": null, "due": null,
        "duration": null, "deadline": null, "parent_id": null, "section_id": null,
        "added_at": "2026-05-01T10:00:00Z", "completed_at": null, "updated_at": "V1"
    });
    let more = more.as_object().unwrap().clone();
    row.as_object_mut().unwrap().extend(more);
    row
}

fn read(more: Value) -> Task {
    task(serde_json::from_value(row(more)).unwrap(), "P1", berlin())
}

fn new_task() -> NewTask {
    NewTask {
        keep_what_landed: false,
        ..NewTask::copy_of(&read(json!({})))
    }
}

/// What a busy Todoist says to a command.
fn busy() -> Value {
    json!({ "error": "Later.", "http_code": 429, "error_extra": { "retry_after": 35 } })
}

// ── Reading ────────────────────────────────────────────────────────

#[test]
fn a_task_is_read() {
    let task = read(json!({
        "description": "From the bakery", "priority": 4, "responsible_uid": "u1",
        "due": { "date": "2026-05-22" }, "deadline": { "date": "2026-05-25" },
        "parent_id": "T0", "section_id": "S1", "updated_at": "2026-05-02T10:00:00.5Z"
    }));
    assert_eq!(
        (&*task.id, &*task.list_id, &*task.title),
        ("T1", "P1", "Bread")
    );
    assert_eq!(task.description.as_deref(), Some("From the bakery"));
    assert_eq!(
        (task.status, task.priority),
        (TaskStatus::Open, TaskPriority::High)
    );
    assert_eq!(task.deadline_date, Some(day("2026-05-25")));
    assert_eq!(task.parent_id.as_deref(), Some("T0"));
    assert_eq!(task.section_id.as_deref(), Some("S1"));
    assert_eq!(task.assignees[0].id, "u1");
    assert_eq!(task.created_at.to_rfc3339(), "2026-05-01T10:00:00+00:00");
    assert_eq!(
        task.updated_at.to_rfc3339(),
        "2026-05-02T10:00:00.500+00:00"
    );
    // However Todoist spells it.
    for same in ["2026-05-02T10:00:00.5Z", "2026-05-02T12:00:00.500000+02:00"] {
        assert_eq!(read(json!({ "updated_at": same })).etag, task.etag);
    }

    let bare = read(json!({ "priority": 2, "responsible_uid": "" }));
    assert_eq!((bare.description, bare.priority), (None, TaskPriority::Low));
    assert_eq!((bare.scheduled_date, bare.assignees.len()), (None, 0));
    assert_eq!(read(json!({ "priority": 1 })).priority, TaskPriority::Low);
    assert_eq!(
        read(json!({ "priority": 3 })).priority,
        TaskPriority::Medium
    );
}

/// A day, a time that is the same everywhere, or an instant, which is read on this device's
/// clock.
#[test]
fn a_date_is_read_as_it_is_meant_here() {
    for (due, duration, expected) in [
        (
            json!({ "date": "2026-05-22" }),
            json!(null),
            "2026-05-22 - -",
        ),
        (
            json!({ "date": "2026-05-22T09:30:00" }),
            json!(null),
            "2026-05-22 09:30 -",
        ),
        (
            json!({ "date": "2026-05-22T09:30:00.000000" }),
            json!(null),
            "2026-05-22 09:30 -",
        ),
        (
            json!({ "date": "2026-05-22T22:30:00Z", "timezone": "Europe/London" }),
            json!({ "amount": 45, "unit": "minute" }),
            "2026-05-23 00:30 01:15",
        ),
        // Past midnight, and for days, there is no end on this day.
        (
            json!({ "date": "2026-05-22T23:30:00" }),
            json!({ "amount": 45, "unit": "minute" }),
            "2026-05-22 23:30 -",
        ),
        (
            json!({ "date": "2026-05-22T09:30:00" }),
            json!({ "amount": 2, "unit": "day" }),
            "2026-05-22 09:30 -",
        ),
        (json!({ "date": "someday" }), json!(null), "- - -"),
        (json!(null), json!(null), "- - -"),
    ] {
        let said = due.to_string();
        let task = read(json!({ "due": due, "duration": duration }));
        let clock = |it: Option<NaiveTime>| {
            it.map_or_else(|| "-".to_owned(), |it| it.format("%H:%M").to_string())
        };
        let date = task
            .scheduled_date
            .map_or_else(|| "-".to_owned(), |it| it.to_string());
        let read = [
            date,
            clock(task.scheduled_time),
            clock(task.scheduled_end_time),
        ];
        assert_eq!(read.join(" "), expected, "{said}");
    }
}

const COMPLETED: &str = "GET /tasks/completed/by_completion_date?project_id=P1&since=&until=";

/// The completed tasks come from a list of their own. One that repeats is in both lists, once
/// for every turn of it that is done, and goes on.
#[tokio::test]
async fn the_open_tasks_and_those_completed_lately_are_read() {
    let mut todoist = Fake::new().await;
    let every_day = json!({ "date": "2026-05-22", "is_recurring": true, "string": "every day" });
    let open = json!([
        row(json!({ "id": "open", "responsible_uid": "u1" })),
        row(json!({ "id": "checked off meanwhile" })),
        row(json!({ "id": "repeats", "due": every_day })),
        row(json!({ "id": "deleted", "is_deleted": true }))
    ]);
    let at = "2026-05-22T15:00:00Z";
    let done = |id: &str| row(json!({ "id": id, "completed_at": at }));
    let completed = json!([done("checked off meanwhile"), done("repeats"), done("done")]);
    let completed = json!({ "items": completed, "next_cursor": null });
    todoist
        .says("GET /tasks?project_id=P1", page(open.clone()))
        .await;
    todoist.says(COMPLETED, completed).await;
    let people = json!([{ "id": "u1", "name": "Ada", "email": "ada@example.org" }]);
    todoist
        .says("GET /projects/P1/collaborators", page(people))
        .await;
    let tasks = get_tasks(&todoist.client(), "P1").await.unwrap();
    let read = tasks
        .iter()
        .map(|it| (&*it.id, it.status, it.completed_at.is_some()));
    let expected = [
        ("open", TaskStatus::Open, false),
        ("repeats", TaskStatus::Open, false),
        ("checked off meanwhile", TaskStatus::Completed, true),
        ("done", TaskStatus::Completed, true),
    ];
    assert_eq!(read.collect::<Vec<_>>(), expected);
    assert_eq!(tasks[0].assignees[0].name, "Ada");
    // A rule is told in Todoist's own words.
    let said = |text: &str| Some(UnreadRepeat::Said { text: text.into() });
    let repeats = tasks.iter().map(|it| it.unread_repeat.clone());
    assert_eq!(
        repeats.collect::<Vec<_>>(),
        [None, said("every day"), None, None]
    );

    // Where Todoist does not tell the completed ones, the others are there all the same. One
    // that is busy or broken is no answer.
    for (status, is_read) in [(403, true), (200, true), (429, false), (500, false)] {
        let mut todoist = Fake::new().await;
        todoist
            .says("GET /tasks", page(json!([row(json!({}))])))
            .await;
        todoist.answers(COMPLETED, status, json!({})).await;
        let tasks = get_tasks(&todoist.client(), "P1").await;
        assert_eq!(
            tasks.map(|it| it.len()).ok(),
            is_read.then_some(1),
            "{status}"
        );
    }
}

// ── Saving ─────────────────────────────────────────────────────────

/// A new date for a task keeps what belongs to the old one: its rule, and its zone.
#[test]
fn a_date_is_written_the_way_it_was_said() {
    let rule = json!({
        "date": "2026-05-22", "is_recurring": true, "string": "jeden Tag", "lang": "de"
    });
    let zoned = json!({ "date": "2026-05-22T07:30:00Z", "timezone": "America/New_York" });
    for (old, at, expected) in [
        (json!(null), None, json!({ "date": "2026-05-23" })),
        (
            json!(null),
            Some("09:30:00"),
            json!({ "date": "2026-05-23T09:30:00" }),
        ),
        (
            json!({ "date": "2026-05-22", "string": "tomorrow", "lang": "en" }),
            None,
            json!({ "date": "2026-05-23" }),
        ),
        (
            rule,
            Some("09:30:00"),
            json!({ "date": "2026-05-23T09:30:00", "string": "jeden Tag", "lang": "de" }),
        ),
        (
            zoned.clone(),
            Some("10:00:00"),
            json!({ "date": "2026-05-23T08:00:00Z", "timezone": "America/New_York" }),
        ),
        (zoned, None, json!({ "date": "2026-05-23" })),
    ] {
        let case = format!("{old} {at:?}");
        let old: Option<Due> = serde_json::from_value(old).unwrap();
        let due = due(day("2026-05-23"), at.map(time), old, berlin());
        assert_eq!(due.said(), expected, "{case}");
    }
}

/// Saves what `change` makes of the task `stands`, and answers it with the commands that took.
async fn save(stands: Value, change: impl Fn(&mut Task)) -> (Task, Vec<(String, Value)>) {
    let mut todoist = Fake::new().await;
    todoist.says("GET /tasks/T1", row(stands.clone())).await;
    todoist.obeys(&[]).await;
    let mut said = read(stands);
    change(&mut said);
    let saved = update_in(&todoist.client(), &said, berlin()).await.unwrap();
    (saved, todoist.commands())
}

/// What Aperio does not show of a task stays as it is: no field goes along that says the same.
#[tokio::test]
async fn only_what_changed_is_sent() {
    let stands = json!({
        "priority": 1, "description": "Old", "responsible_uid": "u1",
        "due": { "date": "2026-05-22", "is_recurring": true, "string": "every day" },
        "duration": { "amount": 1, "unit": "day" }
    });
    let (same, commands) = save(stands.clone(), |_| {}).await;
    assert_eq!(commands, []);
    assert_eq!(same.etag.as_deref(), Some("V1"));

    let (saved, commands) = save(stands.clone(), |it| it.title = "Rolls".into()).await;
    let expected = json!({ "id": "T1", "content": "Rolls" });
    assert_eq!(commands, [("item_update".to_owned(), expected)]);
    assert_eq!(
        (&*saved.title, saved.scheduled_date),
        ("Rolls", Some(day("2026-05-22")))
    );
    // Todoist does not know of the save yet, so nobody here knows the version it has now.
    assert_eq!(saved.etag, None);

    let (saved, commands) = save(stands, |it| {
        it.description = None;
        it.assignees.clear();
        it.scheduled_date = None;
        it.priority = TaskPriority::Medium;
        it.effort = TaskEffort::Large;
        it.deadline_date = Some(day("2026-05-30"));
    })
    .await;
    let [(kind, args)] = &commands[..] else {
        panic!("{commands:?}");
    };
    assert_eq!(kind, "item_update");
    let mut args = args.clone();
    let description = args["description"].take();
    let expected = json!({
        "id": "T1", "description": null, "priority": 3, "responsible_uid": null, "due": null,
        "duration": null, "deadline": { "date": "2026-05-30" }
    });
    assert_eq!(args, expected);
    // What Todoist has no field for stands behind the description, and comes back from there.
    assert!(
        !description.as_str().unwrap().contains("Old"),
        "{description}"
    );
    let read = read(json!({ "description": description }));
    assert_eq!((read.description, read.effort), (None, TaskEffort::Large));
    assert_eq!(
        (saved.effort, saved.assignees.len()),
        (TaskEffort::Large, 0)
    );
}

/// A save answers what Todoist has then, with the version the next save starts from. In progress
/// is open there.
#[tokio::test]
async fn a_save_ends_with_what_todoist_has() {
    let mut todoist = Fake::new().await;
    todoist.says("GET /tasks/T1", row(json!({}))).await;
    let now = json!({ "content": "Rolls", "priority": 4, "updated_at": "V2" });
    todoist.says("GET /tasks/T1", row(now)).await;
    todoist.obeys(&[]).await;
    let mut said = read(json!({}));
    said.title = "Rolls".into();
    said.status = TaskStatus::InProgress;
    let saved = update_in(&todoist.client(), &said, berlin()).await.unwrap();
    assert_eq!(saved.etag.as_deref(), Some("V2"));
    assert_eq!(
        (saved.status, saved.priority),
        (TaskStatus::InProgress, TaskPriority::High)
    );
}

/// Checking off a turn brings the next one, and a turn that somebody checked off already is not
/// checked off for the next one.
#[tokio::test]
async fn a_repeating_task_loses_no_turn() {
    let on = |date: &str, version: &str| {
        let due = json!({ "date": date, "is_recurring": true, "string": "every day" });
        json!({ "due": due, "updated_at": version })
    };
    let done = |it: &Value| Task {
        status: TaskStatus::Completed,
        ..read(it.clone())
    };
    let (early, late) = ("2026-05-22T08:00:00+00:00", "2026-05-22T09:00:00+00:00");
    let (first, next) = (on("2026-05-22", early), on("2026-05-23", late));
    let completed = |at: &str| {
        let turn = row(json!({ "completed_at": at }));
        json!({ "items": [turn], "next_cursor": null })
    };
    for (stands, expected) in [
        (vec![&first, &next], vec!["item_close"]),
        (vec![&next], vec![]),
    ] {
        let mut todoist = Fake::new().await;
        todoist.says(COMPLETED, completed(late)).await;
        for it in stands {
            todoist.says("GET /tasks/T1", row(it.clone())).await;
        }
        todoist.obeys(&[]).await;
        let client = todoist.client();
        let saved = update_in(&client, &done(&first), berlin()).await.unwrap();
        let kinds: Vec<String> = todoist.commands().into_iter().map(|(it, _)| it).collect();
        assert_eq!(kinds, expected);
        assert_eq!(saved.status, TaskStatus::Open, "{expected:?}");
        assert_eq!(saved.scheduled_date, Some(day("2026-05-23")));
        assert_eq!(saved.etag.as_deref(), Some(late));
    }

    // Anything else that changed meanwhile is a conflict: a turn that was only put off is still to
    // do, a task that does not repeat has none, and what was to be saved besides did not arrive.
    let once = json!({ "due": { "date": "2026-05-23" }, "updated_at": late });
    let as_read = done(&first);
    let renamed = Task {
        title: "Rolls".into(),
        ..as_read.clone()
    };
    let moved = Task {
        section_id: Some("S9".into()),
        ..as_read.clone()
    };
    for (said, stands, at) in [
        (&as_read, &next, early),
        (&as_read, &once, late),
        (&renamed, &next, late),
        (&moved, &next, late),
    ] {
        let mut todoist = Fake::new().await;
        todoist.says("GET /tasks/T1", row(stands.clone())).await;
        todoist.says(COMPLETED, completed(at)).await;
        let refused = update_in(&todoist.client(), said, berlin()).await;
        assert!(matches!(refused, Err(TodoistError::Outdated)), "{stands}");
        assert_eq!(todoist.commands().len(), 0);
    }
}

/// How long a task takes may be known without its day, which Aperio does not show.
#[tokio::test]
async fn a_length_without_a_date_stays() {
    for due in [json!(null), json!({ "date": "someday" })] {
        let stands = json!({ "due": due, "duration": { "amount": 15, "unit": "minute" } });
        let (_, commands) = save(stands, |it| it.title = "Rolls".into()).await;
        let expected = json!({ "id": "T1", "content": "Rolls" });
        assert_eq!(commands, [("item_update".to_owned(), expected)]);
    }
}

/// A date in a zone is read on this device's clock. On another one the task says something else,
/// so what was read there is another version.
#[tokio::test]
async fn a_date_of_another_clock_is_another_version() {
    let zoned = json!({ "date": "2026-05-22T07:30:00Z", "timezone": "Europe/Berlin" });
    let everywhere = json!({ "date": "2026-05-22T09:30:00" });
    let new_york = cal_core::device_zone(Some("America/New_York"));
    for (due, is_same) in [(zoned, false), (everywhere, true)] {
        let mut todoist = Fake::new().await;
        todoist
            .says("GET /tasks/T1", row(json!({ "due": due })))
            .await;
        todoist.obeys(&[]).await;
        let mut said = read(json!({ "due": due }));
        said.title = "Rolls".into();
        let saved = update_in(&todoist.client(), &said, new_york).await;
        assert_eq!(saved.is_ok(), is_same, "{due}");
        assert_eq!(todoist.commands().len(), usize::from(is_same), "{due}");
    }
}

/// A planned block is how long it is, in minutes.
#[tokio::test]
async fn a_planned_block_is_a_length() {
    let stands = json!({ "due": { "date": "2026-05-22T09:30:00" } });
    let (saved, commands) = save(stands, |it| it.scheduled_end_time = Some(time("11:00:00"))).await;
    let expected = json!({ "id": "T1", "duration": { "amount": 90, "unit": "minute" } });
    assert_eq!(commands, [("item_update".to_owned(), expected)]);
    assert_eq!(saved.scheduled_end_time, Some(time("11:00:00")));
}

/// A task goes where it is said to be, and only if it is not there.
#[tokio::test]
async fn a_task_goes_where_it_is_said_to_be() {
    let below = |parent: Option<&str>, section: Option<&str>| json!({ "parent_id": parent, "section_id": section });
    for (stands, goes, expected) in [
        (
            below(None, None),
            (None, Some("S1")),
            Some(json!({ "section_id": "S1" })),
        ),
        (
            below(None, Some("S1")),
            (None, None),
            Some(json!({ "project_id": "P1" })),
        ),
        (
            below(None, Some("S1")),
            (Some("T0"), Some("S1")),
            Some(json!({ "parent_id": "T0" })),
        ),
        (
            below(Some("T0"), Some("S1")),
            (None, Some("S1")),
            Some(json!({ "section_id": "S1" })),
        ),
        // A subtask is where its parent is.
        (below(Some("T0"), Some("S1")), (Some("T0"), None), None),
        (below(None, Some("S1")), (None, Some("S1")), None),
    ] {
        let case = format!("{stands} {goes:?}");
        let (_, commands) = save(stands, |it| {
            it.parent_id = goes.0.map(str::to_owned);
            it.section_id = goes.1.map(str::to_owned);
        })
        .await;
        let expected = expected.map(|mut to| {
            to["id"] = json!("T1");
            ("item_move".to_owned(), to)
        });
        assert_eq!(commands, Vec::from_iter(expected), "{case}");
    }
}

/// Checking off, and taking that back. A completed task is not among those Todoist finds by id.
#[tokio::test]
async fn a_task_is_checked_off_and_opened_again() {
    let of = json!({ "id": "T1" });
    let (saved, commands) = save(json!({}), |it| it.status = TaskStatus::Completed).await;
    assert_eq!(commands, [("item_close".to_owned(), of.clone())]);
    assert_eq!(saved.status, TaskStatus::Completed);
    assert!(saved.completed_at.is_some());
    // To Todoist this is open.
    let (saved, commands) = save(json!({}), |it| it.status = TaskStatus::InProgress).await;
    assert_eq!((saved.status, commands), (TaskStatus::InProgress, vec![]));

    let mut todoist = Fake::new().await;
    let missing = json!({ "error": "Task not found", "http_code": 404 });
    todoist.answers("GET /tasks/T1", 404, missing).await;
    let done = row(json!({ "completed_at": "2026-05-22T15:00:00Z" }));
    let path = "GET /tasks/completed/by_completion_date";
    todoist.says(path, json!({ "items": [done] })).await;
    todoist.obeys(&[]).await;
    let client = todoist.client();
    let mut said = Task {
        status: TaskStatus::Completed,
        ..read(json!({}))
    };
    let saved = update_in(&client, &said, berlin()).await.unwrap();
    assert_eq!(todoist.commands(), []);
    assert_eq!(
        saved.completed_at.unwrap().to_rfc3339(),
        "2026-05-22T15:00:00+00:00"
    );
    said.status = TaskStatus::Open;
    said.title = "Rolls".into();
    let saved = update_in(&client, &said, berlin()).await.unwrap();
    assert_eq!((saved.status, saved.completed_at), (TaskStatus::Open, None));
    let renamed = json!({ "id": "T1", "content": "Rolls" });
    let expected = [("item_uncomplete", of), ("item_update", renamed)];
    assert_eq!(
        todoist.commands(),
        expected.map(|(kind, args)| (kind.to_owned(), args))
    );

    said.id = "T2".into();
    todoist.answers("GET /tasks/T2", 404, json!({})).await;
    let gone = update_in(&client, &said, berlin()).await.unwrap_err();
    assert!(matches!(to_core_error(gone), CoreError::NotFound(_)));
}

/// A save goes over the version it was made from and no other.
#[tokio::test]
async fn a_save_over_another_version_is_a_conflict() {
    let mut todoist = Fake::new().await;
    todoist
        .says("GET /tasks/T1", row(json!({ "updated_at": "V2" })))
        .await;
    todoist.obeys(&[]).await;
    let mut said = read(json!({}));
    said.title = "Rolls".into();
    let client = todoist.client();
    let refused = update_in(&client, &said, berlin()).await.unwrap_err();
    assert!(matches!(to_write_error(refused), CoreError::Conflict(_)));
    assert_eq!(todoist.commands(), []);
    // What was saved here last has none to compare.
    said.etag = None;
    update_in(&client, &said, berlin()).await.unwrap();
    assert_eq!(todoist.commands().len(), 1);
}

#[tokio::test]
async fn a_task_is_made_with_all_it_says() {
    let mut todoist = Fake::new().await;
    todoist.obeys(&[]).await;
    let client = todoist.client();
    let assignee = |id: &str| TaskUser {
        id: id.into(),
        name: "Ada".into(),
        email: None,
    };
    let new = NewTask {
        key: Some("0b5c1f0e-6a57-4f5c-9f0e-1f2f3f4f5f60".into()),
        description: Some("From the bakery".into()),
        status: TaskStatus::Completed,
        scheduled_date: Some(day("2026-05-22")),
        scheduled_time: Some(time("09:30:00")),
        scheduled_end_time: Some(time("10:00:00")),
        section_id: Some("S1".into()),
        assignees: vec![assignee(" "), assignee("u1"), assignee("u2")],
        moved_from: MovedFrom::default(),
        ..new_task()
    };
    let key = new.key.clone().unwrap();
    let again = new.clone();
    let made = create_in(&client, "P1", new, berlin()).await.unwrap();
    let args = json!({
        "project_id": "P1", "section_id": "S1", "content": "Bread",
        "description": "From the bakery", "priority": 2, "responsible_uid": "u1",
        "due": { "date": "2026-05-22T09:30:00" }, "duration": { "amount": 30, "unit": "minute" }
    });
    let expected = [("item_add", args), ("item_close", json!({ "id": key }))];
    assert_eq!(
        todoist.commands(),
        expected.map(|(kind, args)| (kind.to_owned(), args))
    );
    assert_eq!((&*made.id, &*made.list_id), (MADE, "P1"));
    assert_eq!(made.status, TaskStatus::Completed);
    assert_eq!(made.scheduled_end_time, Some(time("10:00:00")));
    assert_eq!(
        (made.assignees, made.left_out.len()),
        (vec![assignee("u1")], 0)
    );
    // Sent again after an answer that was lost, the commands are the same ones to Todoist.
    let called = todoist.uuids();
    assert!(called[0] == key && called[1] != key, "{called:?}");
    create_in(&client, "P1", again, berlin()).await.unwrap();
    assert_eq!(todoist.uuids(), called);
    todoist.commands();

    let below = NewTask {
        parent_id: Some("T0".into()),
        section_id: Some("S1".into()),
        ..new_task()
    };
    let made = create_in(&client, "P1", below, berlin()).await.unwrap();
    assert_eq!(made.parent_id.as_deref(), Some("T0"));
    let (_, args) = todoist.commands().remove(0);
    let expected =
        json!({ "project_id": "P1", "parent_id": "T0", "content": "Bread", "priority": 2 });
    assert_eq!(args, expected);
}

/// A new task whose check-off failed stands, open: its save is made in part, and the copy of a
/// moved task names what it lacks.
#[tokio::test]
async fn a_new_task_stands_without_its_check_off() {
    let mut todoist = Fake::new().await;
    todoist.obeys(&[("item_close", busy())]).await;
    let client = todoist.client();
    let done = NewTask {
        status: TaskStatus::Completed,
        ..new_task()
    };
    let failed = create_in(&client, "P1", done.clone(), berlin()).await;
    let failed = to_write_error(failed.unwrap_err());
    assert!(
        failed.is_partly_saved() && !failed.status_landed(),
        "{failed:?}"
    );
    let copy = NewTask {
        keep_what_landed: true,
        ..done
    };
    let copy = create_in(&client, "P1", copy, berlin()).await.unwrap();
    assert_eq!(
        (&*copy.id, copy.status, copy.completed_at),
        (MADE, TaskStatus::Open, None)
    );
    let [left_out] = &copy.left_out[..] else {
        panic!("{:?}", copy.left_out);
    };
    assert_eq!(left_out.part, TaskPart::Status);
    // The copy stands, so nothing waits for its check-off (§9.4.5a).
    let cause = left_out.cause.as_ref().unwrap();
    assert_eq!(
        (&*cause.text(), cause.wait_ms),
        ("provider-busy: http-429", None)
    );
}

/// Todoist goes on behind a command that failed. Where another one stood the save is made in
/// part, and the task counts as checked off only if that was done.
#[tokio::test]
async fn a_save_can_be_made_in_part() {
    let refused = json!({ "error": "No.", "error_tag": "FORBIDDEN", "http_code": 403 });
    for (fails, is_part, is_checked_off) in [
        (vec!["item_update"], true, true),
        (vec!["item_move"], true, true),
        (vec!["item_close"], true, false),
        (vec!["item_move", "item_close"], true, false),
        (vec!["item_update", "item_move", "item_close"], false, false),
    ] {
        let mut todoist = Fake::new().await;
        todoist.says("GET /tasks/T1", row(json!({}))).await;
        let why: Vec<_> = fails.iter().map(|it| (*it, refused.clone())).collect();
        todoist.obeys(&why).await;
        let mut said = read(json!({}));
        said.title = "Rolls".into();
        said.section_id = Some("S1".into());
        said.status = TaskStatus::Completed;
        let failed = update_in(&todoist.client(), &said, berlin())
            .await
            .unwrap_err();
        let failed = to_write_error(failed);
        assert_eq!(todoist.commands().len(), 3);
        assert_eq!(failed.is_partly_saved(), is_part, "{fails:?}: {failed:?}");
        assert_eq!(
            failed.status_landed(),
            is_checked_off,
            "{fails:?}: {failed:?}"
        );
        assert_eq!(failed.never_landed(), !is_part, "{fails:?}: {failed:?}");
    }
}

/// A command that failed is what an answer of its own would be.
#[tokio::test]
async fn a_refused_command_is_todoists_refusal() {
    for (status, said) in [
        (
            json!({ "error": "Invalid argument value", "error_code": 20, "http_code": 400 }),
            "server-refused: HTTP 400: Invalid argument value",
        ),
        (busy(), "provider-busy: http-429 wait=35"),
        // Todoist says 400 to a task it does not know.
        (
            json!({ "error": "Gone.", "error_tag": "ITEM_NOT_FOUND", "http_code": 400 }),
            "Gone.",
        ),
        // The plan's limit is no throttle, whatever wait it names.
        (
            json!({
                "error": "Full.", "error_tag": "MAX_ITEMS_LIMIT_REACHED", "http_code": 403,
                "error_extra": { "retry_after": 60 }
            }),
            "server-refused: HTTP 403: Full.",
        ),
        // It did not understand.
        (
            json!({ "error": "Invalid temporary id", "error_code": 15 }),
            "server-refused: HTTP 400: Invalid temporary id",
        ),
    ] {
        let mut todoist = Fake::new().await;
        todoist.obeys(&[("item_delete", status.clone())]).await;
        let failed = delete_task(&todoist.client(), "T1").await.unwrap_err();
        assert_eq!(to_write_error(failed).message(), said, "{status}");
        assert_eq!(
            todoist.commands(),
            [("item_delete".to_owned(), json!({ "id": "T1" }))]
        );
    }

    // A command Todoist says nothing of may have been carried out.
    let mut todoist = Fake::new().await;
    todoist
        .says("POST /sync", json!({ "sync_status": {} }))
        .await;
    let silent = delete_task(&todoist.client(), "T1").await.unwrap_err();
    assert!(!to_write_error(silent).never_landed());
    // A request that found no server was not.
    let nowhere = TodoistClient::at("http://127.0.0.1:1", "x".into(), reqwest::Client::new());
    let unreached = to_write_error(delete_task(&nowhere, "T1").await.unwrap_err());
    assert_eq!(unreached.class(), cal_core::ErrorClass::Unreached);
}
