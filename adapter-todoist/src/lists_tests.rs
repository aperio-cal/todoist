use cal_core::{Error as CoreError, TasksFeature};
use serde_json::json;

use super::*;
use crate::fake::{page, Fake};
use crate::TodoistAdapter;

fn adapter(todoist: &Fake) -> TodoistAdapter {
    TodoistAdapter {
        client: todoist.client(),
    }
}

/// Todoist hands out pages. What moved to a later one meanwhile counts once.
#[tokio::test]
async fn every_page_of_the_projects_is_read() {
    let mut todoist = Fake::new().await;
    let first = json!([
        { "id": "1", "name": "Work", "color": "sky_blue" },
        { "id": "2", "name": "Old", "is_archived": true },
        { "id": "3", "name": "Gone", "is_deleted": true }
    ]);
    let second = json!([
        { "id": "1", "name": "Work", "color": "sky_blue" },
        { "id": "4", "name": "Below", "color": "new", "parent_id": "1", "is_frozen": true }
    ]);
    let first = json!({ "results": first, "next_cursor": "more" });
    todoist.says("GET /projects?limit=200", first).await;
    todoist
        .says("GET /projects?cursor=more", page(second))
        .await;
    let lists = adapter(&todoist).list_task_lists().await.unwrap();
    let names: Vec<_> = lists.iter().map(|it| &*it.name).collect();
    assert_eq!(names, ["Work", "Below"]);
    let (work, below) = (&lists[0], &lists[1]);
    assert_eq!(work.color.as_ref().unwrap().hex, "#319dc0");
    assert_eq!((&work.parent_id, work.read_only), (&None, false));
    // A colour of a later Todoist's is none.
    assert_eq!(below.color, None);
    assert_eq!(
        (below.parent_id.as_deref(), below.read_only),
        (Some("1"), true)
    );
}

/// A list that comes back to where it was would be read forever.
#[tokio::test]
async fn a_list_that_does_not_end_is_an_error() {
    let mut todoist = Fake::new().await;
    let turns = json!({ "results": [], "next_cursor": "round" });
    todoist.says("GET /projects", turns).await;
    let read = adapter(&todoist).list_task_lists().await;
    assert!(matches!(read, Err(CoreError::Protocol(_))), "{read:?}");
}

#[tokio::test]
async fn projects_and_sections_are_made_renamed_and_deleted() {
    let mut todoist = Fake::new().await;
    let adapter = adapter(&todoist);
    let project = |name: &str| json!({ "id": "9", "name": name });
    let asked = json!({ "name": "Trip", "parent_id": "1" });
    todoist
        .expects("POST /projects", asked, project("Trip"))
        .await;
    let made = adapter.create_task_list("Trip", Some("1")).await.unwrap();
    assert_eq!((&*made.id, &*made.name), ("9", "Trip"));
    let asked = json!({ "name": "Journey" });
    todoist
        .expects("POST /projects/9", asked, project("Journey"))
        .await;
    adapter.rename_task_list("9", "Journey").await.unwrap();
    todoist
        .answers("DELETE /projects/9", 204, json!(null))
        .await;
    adapter.delete_task_list("9").await.unwrap();

    // They stand in Todoist's order.
    let rows = json!([
        { "id": "s3", "name": "Third" },
        { "id": "s2", "name": "Second", "order_key": "b" },
        { "id": "s0", "name": "Old", "order_key": "0", "is_archived": true },
        { "id": "s1", "name": "First", "order_key": "a" }
    ]);
    todoist.says("GET /sections?project_id=9", page(rows)).await;
    let sections = adapter.list_sections("9").await.unwrap();
    let sections = sections
        .into_iter()
        .map(|it| (it.order, it.name, it.list_id));
    let expected = [(0, "First"), (1, "Second"), (2, "Third")];
    let expected = expected.map(|(at, name)| (at, name.to_owned(), "9".to_owned()));
    assert_eq!(sections.collect::<Vec<_>>(), expected);
    let section = |id: &str, name: &str| json!({ "id": id, "name": name });
    let asked = json!({ "project_id": "9", "name": "Fourth" });
    todoist
        .expects("POST /sections", asked, section("s4", "Fourth"))
        .await;
    let made = adapter.create_section("9", "Fourth").await.unwrap();
    assert_eq!((&*made.id, made.order), ("s4", 3));
    let asked = json!({ "name": "Other" });
    todoist
        .expects("POST /sections/s2", asked, section("s2", "Other"))
        .await;
    let renamed = adapter.update_section("9", "s2", "Other").await.unwrap();
    assert_eq!((&*renamed.name, renamed.order), ("Other", 1));
    todoist
        .answers("DELETE /sections/s2", 204, json!(null))
        .await;
    adapter.delete_section("9", "s2").await.unwrap();
}

/// An id is one part of a path, whatever stands in it.
#[test]
fn an_id_names_no_other_path() {
    assert_eq!(in_path("6Jf8VQXxpwv56VQ7"), "6Jf8VQXxpwv56VQ7");
    assert_eq!(in_path("../user?x"), "%2E%2E%2Fuser%3Fx");
}

/// Who can be given a task, and who this is. In a project that cannot be shared nobody can; a
/// failed read does not say so.
#[tokio::test]
async fn a_projects_people_are_named() {
    let mut todoist = Fake::new().await;
    let people = json!([
        { "id": "u1", "name": "Ada", "email": "ada@example.org" },
        { "id": "u2", "name": " ", "email": "bo@example.org" },
        { "id": "u3" }
    ]);
    todoist
        .says("GET /projects/1/collaborators", page(people))
        .await;
    let adapter = adapter(&todoist);
    let members = adapter.list_task_list_members("1").await.unwrap();
    let names: Vec<_> = members.iter().map(|it| &*it.name).collect();
    assert_eq!(names, ["Ada", "bo@example.org", "User u3"]);
    todoist
        .answers("GET /projects/2/collaborators", 403, json!({}))
        .await;
    assert_eq!(adapter.list_task_list_members("2").await.unwrap(), []);
    todoist
        .answers("GET /projects/3/collaborators", 500, json!({}))
        .await;
    assert!(adapter.list_task_list_members("3").await.is_err());

    let me = json!({ "id": "u1", "full_name": "Ada", "email": "ada@example.org", "token": "x" });
    todoist.says("GET /user", me).await;
    let me = adapter.current_user().await.unwrap();
    assert_eq!(me.as_ref(), members.first());
}

/// A share is named by the mail address, which takes it back, also where its invitation waits.
#[tokio::test]
async fn a_project_is_shared_by_mail_address() {
    let mut todoist = Fake::new().await;
    let share = |project: &str, user: &str, state: &str, is_deleted: bool| {
        json!({
            "project_id": project, "user_id": user, "state": state, "is_deleted": is_deleted
        })
    };
    let all = json!({
        "collaborators": [
            { "id": "u1", "full_name": "Ada", "email": "ada@example.org" },
            { "id": "u2", "full_name": "Bo", "email": "bo@example.org" }
        ],
        "collaborator_states": [
            share("1", "u1", "active", false), share("1", "u2", "invited", false),
            share("1", "u3", "active", false), share("1", "u4", "active", true),
            share("1", "u5", "inactive", false), share("1", "u6", "deleted", false),
            share("2", "u2", "active", false)
        ]
    });
    todoist.says("POST /sync", all).await;
    let adapter = adapter(&todoist);
    let shares = adapter.list_task_list_shares("1").await.unwrap();
    let shares = shares
        .iter()
        .map(|it| (&*it.user.id, &*it.user.name, it.pending));
    let expected = [
        ("ada@example.org", "Ada", false),
        ("bo@example.org", "Bo", true),
        ("u3", "User u3", false),
    ];
    assert_eq!(shares.collect::<Vec<_>>(), expected);

    todoist.obeys(&[]).await;
    let email = "cy@example.org";
    adapter
        .add_task_list_member("1", email, None)
        .await
        .unwrap();
    adapter.remove_task_list_member("1", email).await.unwrap();
    let args = json!({ "project_id": "1", "email": email });
    let expected = ["share_project", "delete_collaborator"];
    let expected = expected.map(|it| (it.to_owned(), args.clone()));
    assert_eq!(todoist.commands(), expected);

    let why = json!({ "error": "No.", "error_tag": "FORBIDDEN", "http_code": 403 });
    todoist.obeys(&[("share_project", why)]).await;
    let refused = adapter.add_task_list_member("1", email, None).await;
    let refused = refused.unwrap_err();
    assert!(
        refused.refusal().is_some() && refused.never_landed(),
        "{refused:?}"
    );
}

/// What a failed answer is to the core. Only a 429 names a wait, the longer one of its two.
#[tokio::test]
async fn a_failed_answer_says_what_it_is() {
    let wait = |secs: Value| json!({ "error": "No.", "error_extra": { "retry_after": secs } });
    for (status, body, is_what) in [
        (401, wait(json!(9)), "Authentication"),
        (403, json!({}), "Authentication"),
        (404, json!({}), "NotFound"),
        (500, wait(json!(9)), "Protocol"),
        (429, wait(json!(9.5)), "9.5s"),
        (429, wait(json!(0)), "None"),
        (429, wait(json!("soon")), "None"),
    ] {
        let mut todoist = Fake::new().await;
        todoist.answers("GET /projects", status, body.clone()).await;
        let client = todoist.client();
        let err = list_task_lists(&client).await.unwrap_err();
        let said = match &err {
            TodoistError::Busy { retry_after } => {
                let wait = retry_after.map(|it| format!("{it:?}"));
                assert!(crate::to_core_error(err).is_provider_busy());
                wait.unwrap_or_else(|| "None".into())
            }
            _ => format!("{:?}", crate::to_core_error(err)),
        };
        assert!(said.starts_with(is_what), "{status} {body}: {said}");
    }
}

/// The account's own row names its token: no error may quote it.
#[tokio::test]
async fn an_answer_that_does_not_read_is_not_quoted() {
    let mut todoist = Fake::new().await;
    todoist
        .says("GET /user", json!({ "token": "secret-too" }))
        .await;
    let err = current_user(&todoist.client()).await.unwrap_err();
    assert!(!err.to_string().contains("secret-too"), "{err}");
}
