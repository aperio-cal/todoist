//! A Todoist for the tests. It answers as it is told and notes the commands it gets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mockito::{Matcher, Server, ServerGuard};
use serde_json::{json, Value};

use crate::api::TodoistClient;

/// The name Todoist gives whatever is made here.
pub const MADE: &str = "made";

pub struct Fake {
    server: ServerGuard,
    commands: Arc<Mutex<Vec<(String, Value)>>>,
    uuids: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    pub async fn new() -> Self {
        Self {
            server: Server::new_async().await,
            commands: Arc::default(),
            uuids: Arc::default(),
        }
    }

    pub fn client(&self) -> TodoistClient {
        TodoistClient::at(&self.server.url(), "secret".into(), reqwest::Client::new())
    }

    /// Answers a `request` such as `GET /tasks/1` with `body`. Of a path with a query every text
    /// in it has to be asked.
    pub async fn says(&mut self, request: &str, body: Value) {
        self.answers(request, 200, body).await;
    }

    pub async fn answers(&mut self, request: &str, status: usize, body: Value) {
        let (method, path) = request.split_once(' ').unwrap();
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query = query.split('&').filter(|it| !it.is_empty());
        let query = query.map(|it| Matcher::Regex(it.into())).collect();
        let mock = self
            .server
            .mock(method, path)
            .match_query(Matcher::AllOf(query));
        let token = mock.match_header("authorization", "Bearer secret");
        let answer = token.with_status(status).with_body(body.to_string());
        answer.create_async().await;
    }

    /// Takes one of these for an answer to a question the tests ask of a body.
    pub async fn expects(&mut self, request: &str, asked: Value, body: Value) {
        let (method, path) = request.split_once(' ').unwrap();
        let mock = self
            .server
            .mock(method, path)
            .match_body(Matcher::Json(asked));
        mock.with_body(body.to_string()).create_async().await;
    }

    /// Carries out commands. Of `refused` each names a kind of them and what Todoist says to it.
    pub async fn obeys(&mut self, refused: &[(&str, Value)]) {
        let refused = refused
            .iter()
            .map(|(kind, why)| ((*kind).to_owned(), why.clone()));
        let refused: HashMap<String, Value> = refused.collect();
        let (noted, uuids) = (Arc::clone(&self.commands), Arc::clone(&self.uuids));
        let answer = move |request: &mockito::Request| {
            let form = request.utf8_lossy_body().unwrap().into_owned();
            let form = reqwest::Url::parse(&format!("http://form/?{form}")).unwrap();
            let (_, commands) = form.query_pairs().find(|(it, _)| it == "commands").unwrap();
            let commands: Vec<Value> = serde_json::from_str(&commands).unwrap();
            let (mut status, mut ids) = (json!({}), json!({}));
            for mut it in commands {
                let kind = it["type"].as_str().unwrap().to_owned();
                let uuid = it["uuid"].as_str().unwrap();
                uuids.lock().unwrap().push(uuid.to_owned());
                status[uuid] = refused.get(&kind).cloned().unwrap_or(json!("ok"));
                if let (Some(made), "ok") =
                    (it["temp_id"].as_str(), status[uuid].as_str().unwrap_or(""))
                {
                    ids[made] = json!(MADE);
                }
                noted.lock().unwrap().push((kind, it["args"].take()));
            }
            let said = json!({ "sync_status": status, "temp_id_mapping": ids });
            said.to_string().into()
        };
        let mock = self
            .server
            .mock("POST", "/sync")
            .match_body(Matcher::Regex("commands=".into()));
        mock.with_body_from_request(answer).create_async().await;
    }

    /// The commands it got since this was asked last.
    pub fn commands(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.commands.lock().unwrap())
    }

    /// What the commands called themselves since this was asked last.
    pub fn uuids(&self) -> Vec<String> {
        std::mem::take(&mut self.uuids.lock().unwrap())
    }
}

/// A page of rows, the last one.
pub fn page(rows: Value) -> Value {
    json!({ "results": rows, "next_cursor": null })
}
