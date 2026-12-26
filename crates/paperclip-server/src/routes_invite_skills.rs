//! What an agent from outside reads before it joins: the skill that tells it
//! how to work here, and whether this server reaches it (P97; TS
//! `routes/access.ts`). Plan: `docs/plans/parity/p97-skills-of-invitations.md`.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use reqwest::Url;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{ClientIp, onboarding_invite, rate_limit_token_route};
use crate::services::agent_files::blocking;
use crate::services::built_in_skills;
use crate::services::skill_scan::parse_frontmatter;
use crate::ssrf::{self, Barred, GuardedEndpoint};

/// The one that an invited agent gets.
const FOR_GUESTS: &str = "paperclip";
const INDEX: [&str; 4] = [
    "paperclip",
    "para-memory-files",
    "paperclip-create-agent",
    "paperclip-converting-plans-to-tasks",
];
/// What a program that has no such address still answers when it is there.
const IS_THERE: [u16; 8] = [401, 403, 404, 405, 422, 500, 501, 200];
const USUAL_WAIT: f64 = 5_000.0;
const SHORTEST_WAIT: f64 = 1_000.0;
const LONGEST_WAIT: f64 = 15_000.0;
/// So many skills of the host are listed, and so much is read of each.
const MOST_ON_HOST: usize = 500;
const HEAD: u64 = 64 * 1024;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/skills/available", get(available))
        .route("/api/skills/index", get(index))
        .route("/api/skills/{name}", get(text))
        .route("/api/invites/{token}/skills/index", get(index_of_invite))
        .route("/api/invites/{token}/skills/{name}", get(text_of_invite))
        .route("/api/invites/{token}/test-resolution", get(test_resolution))
}

fn known(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        _ => Ok(()),
    }
}

fn markdown(name: &str) -> Result<Response, ApiError> {
    let name = name.trim().to_ascii_lowercase();
    let text = built_in_skills::text_of(&name);
    let text = text.ok_or_else(|| ApiError::not_found("Skill not found"))?;
    let kind = [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")];
    Ok((kind, text).into_response())
}

async fn index(actor: Actor) -> Result<Json<Value>, ApiError> {
    known(&actor)?;
    let skills = INDEX.map(|name| json!({ "name": name, "path": format!("/api/skills/{name}") }));
    Ok(Json(json!({ "skills": skills })))
}

async fn text(actor: Actor, Path(name): Path<String>) -> Result<Response, ApiError> {
    known(&actor)?;
    markdown(&name)
}

async fn available(actor: Actor) -> Result<Json<Value>, ApiError> {
    known(&actor)?;
    // They are about the host.
    let on_host = match actor.require_instance_admin() {
        Ok(()) => blocking(|| Ok(on_host())).await?,
        Err(_) => Vec::new(),
    };
    Ok(Json(json!({ "skills": listed(on_host) })))
}

/// Those that come with Paperclip and those of the host that are no other
/// ones by the same name.
fn listed(on_host: Vec<(String, String)>) -> Vec<Value> {
    let mut skills: Vec<(String, String, bool)> = built_in_skills::described()
        .map(|(name, description)| (name.to_owned(), description.to_owned(), true))
        .collect();
    for (name, description) in on_host {
        if skills.iter().all(|(other, ..)| *other != name) {
            skills.push((name, description, false));
        }
    }
    skills.sort();
    skills
        .into_iter()
        .map(|(name, description, is_ours)| {
            json!({ "name": name, "description": description, "isPaperclipManaged": is_ours })
        })
        .collect()
}

/// The skills that Claude Code finds by itself on this host.
fn on_host() -> Vec<(String, String)> {
    let home = std::env::var_os("CLAUDE_HOME").filter(|home| !home.is_empty());
    let home = home.map(PathBuf::from).or_else(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        home.map(|home| home.join(".claude"))
    });
    home.map_or_else(Vec::new, |home| skills_in(home.join("skills")))
}

fn skills_in(folder: PathBuf) -> Vec<(String, String)> {
    let Ok(all) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    all.flatten()
        .filter(|one| one.path().is_dir())
        .map(|one| (one.file_name().to_string_lossy().into_owned(), one.path()))
        .filter(|(name, _)| !name.starts_with('.'))
        .take(MOST_ON_HOST)
        .map(|(name, folder)| {
            let file = folder.join("SKILL.md");
            let mut head = Vec::new();
            // Not a pipe, which would never end.
            if file.is_file()
                && let Ok(file) = File::open(&file)
                && let Err(error) = file.take(HEAD).read_to_end(&mut head)
            {
                tracing::warn!(name, %error, "could not read a skill of this host");
            }
            let mut said = parse_frontmatter(&String::from_utf8_lossy(&head));
            (name, said.remove("description").unwrap_or_default())
        })
        .collect()
}

async fn index_of_invite(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<Json<Value>, ApiError> {
    rate_limit_token_route(&peer)?;
    let token = token.trim();
    onboarding_invite(&state, token).await?;
    let path = format!("/api/invites/{token}/skills/{FOR_GUESTS}");
    Ok(Json(
        json!({ "skills": [{ "name": FOR_GUESTS, "path": path }] }),
    ))
}

async fn text_of_invite(
    State(state): State<AppState>,
    peer: ClientIp,
    Path((token, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    rate_limit_token_route(&peer)?;
    onboarding_invite(&state, token.trim()).await?;
    if !name.trim().eq_ignore_ascii_case(FOR_GUESTS) {
        return Err(ApiError::not_found("Skill not found"));
    }
    markdown(FOR_GUESTS)
}

/// How long to wait for an answer, from what a caller wrote.
fn wait_of(said: Option<&String>) -> Duration {
    let number = said.and_then(|said| match said.trim() {
        "" => Some(0.0),
        said => said.parse::<f64>().ok(),
    });
    let number = number.filter(|number| number.is_finite());
    let wait = number.map_or(USUAL_WAIT, |number| {
        number.floor().clamp(SHORTEST_WAIT, LONGEST_WAIT)
    });
    Duration::from_millis(wait as u64)
}

fn address(said: Option<&String>) -> Result<Url, ApiError> {
    let said = said.map(|said| said.trim()).unwrap_or_default();
    if said.is_empty() {
        return Err(ApiError::bad_request("url query parameter is required"));
    }
    let url = Url::parse(said)
        .map_err(|_| ApiError::bad_request("url must be an absolute http(s) URL"))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err(ApiError::bad_request("url must use http or https")),
    }
}

/// Whether this server reaches an address on the internet.
async fn test_resolution(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    rate_limit_token_route(&peer)?;
    let token = token.trim();
    let invite = onboarding_invite(&state, token).await?;
    let url = address(query.get("url"))?;
    let wait = wait_of(query.get("timeoutMs"));
    // Whoever has the token of an invite must not look around in the network
    // of this server, also where its people may.
    let found = ssrf::resolved(url.clone(), false).await;
    let found = found.map_err(|why| {
        ApiError::bad_request(match why {
            Barred::Private => "url resolves to a private, local, multicast, or reserved address",
            Barred::Unknown => "url hostname could not be resolved",
        })
    })?;
    let mut told = probe(&found, wait).await?;
    told["inviteId"] = invite["id"].clone();
    told["testResolutionPath"] = json!(format!("/api/invites/{token}/test-resolution"));
    told["requestedUrl"] = json!(url.as_str());
    told["timeoutMs"] = json!(wait.as_millis() as u64);
    Ok(Json(told))
}

async fn probe(at: &GuardedEndpoint, wait: Duration) -> Result<Value, ApiError> {
    let client = ssrf::pinned_client(at)?;
    // Nobody signs in anywhere from here, or tries to.
    let mut url = at.url.clone();
    let is_bare = url.set_username("").is_ok() && url.set_password(None).is_ok();
    if !is_bare {
        return Err(ApiError::bad_request("url must be an absolute http(s) URL"));
    }
    let began = Instant::now();
    let answer = client.head(url).timeout(wait).send().await;
    let took = began.elapsed().as_millis() as u64;
    let (status, code, message) = match answer {
        Ok(answer) => {
            let code = answer.status().as_u16();
            if answer.status().is_success() || IS_THERE.contains(&code) {
                let word = format!("Webhook endpoint responded to HEAD with HTTP {code}.");
                ("reachable", Some(code), word)
            } else {
                let word = format!("Webhook endpoint probe returned HTTP {code}.");
                ("unreachable", Some(code), word)
            }
        }
        Err(error) if error.is_timeout() => {
            let wait = wait.as_millis();
            let word = format!("Webhook endpoint probe timed out after {wait}ms.");
            ("timeout", None, word)
        }
        Err(error) => {
            let word = match error.is_connect() {
                true => "Webhook endpoint could not be connected to.",
                false => "Webhook endpoint probe failed.",
            };
            ("unreachable", None, word.to_owned())
        }
    };
    Ok(json!({
        "status": status, "method": "HEAD", "durationMs": took, "httpStatus": code,
        "message": message,
    }))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use super::*;
    use crate::routes_access::hash_token;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn invites_a_guest(&self, token: &str) {
            let until = paperclip_domain::now() + time::Duration::hours(1);
            let hash = hash_token(token);
            let store = &self.state.store;
            let company = Some(self.company);
            let made =
                store.create_invite(company, "company_join", &hash, "both", None, until, None);
            made.await.unwrap();
        }

        async fn tests_address(&self, token: &str, query: &[(&str, &str)]) -> u16 {
            let query = query.iter().map(|(key, value)| (*key, *value));
            let query = query.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let (state, query) = (State(self.state.clone()), Query(query.collect()));
            status_of(test_resolution(state, guest(), Path(token.to_owned()), query).await)
        }
    }

    /// Each from an address of its own, as they are counted.
    fn guest() -> ClientIp {
        ClientIp::of(&Uuid::new_v4().to_string())
    }

    async fn said(answer: Response) -> String {
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX);
        String::from_utf8(body.await.unwrap().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn an_invited_agent_reads_one_skill() {
        let w = World::new().await;
        w.invites_a_guest("guest-1").await;
        let state = || State(w.state.clone());
        let token = |token: &str| Path(token.to_owned());
        let shown = index_of_invite(state(), guest(), token("guest-1")).await;
        let shown = shown.unwrap().0;
        let path = "/api/invites/guest-1/skills/paperclip";
        assert_eq!(
            shown["skills"],
            json!([{ "name": "paperclip", "path": path }])
        );
        let read = async |token: &str, name: &str| {
            let at = Path((token.to_owned(), name.to_owned()));
            text_of_invite(state(), guest(), at).await
        };
        let answer = read("guest-1", "Paperclip").await.unwrap();
        let kind = &answer.headers()[header::CONTENT_TYPE];
        assert_eq!(kind, "text/markdown; charset=utf-8");
        assert!(said(answer).await.starts_with("---\nname: paperclip\n"));
        assert_eq!(status_of(read("guest-1", "paperclip-board").await), 404);
        assert_eq!(status_of(read("guest-2", "paperclip").await), 404);
        w.run("UPDATE invites SET revoked_at = '2026-01-01'", &[])
            .await;
        assert_eq!(status_of(read("guest-1", "paperclip").await), 404);
        let shown = index_of_invite(state(), guest(), token("guest-1")).await;
        assert_eq!(status_of(shown), 404);
        let url = [("url", "https://example.com/")];
        assert_eq!(w.tests_address("guest-1", &url).await, 404);
    }

    #[tokio::test]
    async fn who_is_known_reads_all_that_come_with_paperclip() {
        let w = World::new().await;
        assert_eq!(status_of(index(Actor::None).await), 401);
        assert_eq!(status_of(available(Actor::None).await), 401);
        let read = async |by: &Actor, name: &str| text(by.clone(), Path(name.to_owned())).await;
        assert_eq!(status_of(read(&Actor::None, "paperclip").await), 401);
        let listed = index(w.ann.clone()).await.unwrap().0;
        for one in listed["skills"].as_array().unwrap() {
            let name = one["name"].as_str().unwrap();
            assert_eq!(one["path"], json!(format!("/api/skills/{name}")));
            assert_eq!(status_of(read(&w.ann, name).await), 200, "{name}");
        }
        for name in ["none", "../paperclip", ""] {
            assert_eq!(status_of(read(&w.ann, name).await), 404, "{name}");
        }
        // Not those of the host, as Ann does not run it.
        let all = available(w.ann.clone()).await.unwrap().0;
        let all = all["skills"].as_array().unwrap();
        assert!(all.iter().all(|one| one["isPaperclipManaged"] == true));
        let ours = all.iter().find(|one| one["name"] == "paperclip").unwrap();
        assert!(!ours["description"].as_str().unwrap().is_empty());
    }

    #[test]
    fn skills_of_the_host_are_listed_beside_ours() {
        let of_host = ["mine", "paperclip"].map(|name| (name.to_owned(), "Local".to_owned()));
        let all = listed(of_host.to_vec());
        let named =
            |name: &str| -> Vec<&Value> { all.iter().filter(|one| one["name"] == name).collect() };
        let mine = json!({ "name": "mine", "description": "Local", "isPaperclipManaged": false });
        assert_eq!(named("mine"), [&mine]);
        let ours = named("paperclip");
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0]["isPaperclipManaged"], true);
        assert_ne!(ours[0]["description"], "Local");
    }

    #[test]
    fn the_skills_of_a_host_are_its_folders() {
        let home = std::env::temp_dir().join(format!("paperclip-p97-{}", Uuid::new_v4()));
        for name in ["one", "two", ".hidden"] {
            std::fs::create_dir_all(home.join(name)).unwrap();
        }
        std::fs::write(home.join("file"), "").unwrap();
        let text = "---\nname: one\ndescription: Does it\n---\n";
        std::fs::write(home.join("one/SKILL.md"), text).unwrap();
        let mut found = skills_in(home.clone());
        found.sort();
        let expected = [("one", "Does it"), ("two", "")];
        let expected = expected.map(|(name, text)| (name.to_owned(), text.to_owned()));
        assert_eq!(found, expected);
        assert!(skills_in(home.join("none")).is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_wait_has_its_limits() {
        for (said, expected) in [
            (None, 5_000),
            (Some("soon"), 5_000),
            (Some("inf"), 5_000),
            (Some(""), 1_000),
            (Some("-3"), 1_000),
            (Some("2500.9"), 2_500),
            (Some("99999"), 15_000),
        ] {
            let said = said.map(str::to_owned);
            assert_eq!(wait_of(said.as_ref()).as_millis(), expected, "{said:?}");
        }
    }

    #[tokio::test]
    async fn a_guest_does_not_look_around_here() {
        let w = World::new().await;
        w.invites_a_guest("guest-3").await;
        assert_eq!(w.tests_address("guest-3", &[]).await, 400);
        for url in [
            "example.com",
            "ftp://example.com/",
            "http://localhost:3100/",
            "http://127.0.0.1:3100/",
            "http://2130706433/",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/",
            "http://[::ffff:192.168.0.1]/",
            "http://[::7f00:1]/",
            "http://[fec0::2]/",
        ] {
            let status = w.tests_address("guest-3", &[("url", url)]).await;
            assert_eq!(status, 400, "{url}");
        }
    }

    /// A server that answers so once, or never.
    async fn at(answer: Option<&'static str>) -> GuardedEndpoint {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut asked = [0; 1024];
            let length = socket.read(&mut asked).await.unwrap();
            let asked = String::from_utf8_lossy(&asked[..length]).to_lowercase();
            assert!(asked.starts_with("head /hook"));
            assert!(!asked.contains("authorization"));
            match answer {
                Some(answer) => socket.write_all(answer.as_bytes()).await.unwrap(),
                None => std::future::pending().await,
            }
        });
        GuardedEndpoint {
            url: format!("http://ann:secret@127.0.0.1:{port}/hook")
                .parse()
                .unwrap(),
            host: "127.0.0.1".to_owned(),
            addresses: vec!["127.0.0.1".parse().unwrap()],
        }
    }

    #[tokio::test]
    async fn what_an_address_answers_is_told() {
        let wait = Duration::from_secs(5);
        for (answer, status, code) in [
            ("HTTP/1.1 204 No Content\r\n\r\n", "reachable", 204),
            (
                "HTTP/1.1 405 No\r\ncontent-length: 0\r\n\r\n",
                "reachable",
                405,
            ),
            // It is not followed.
            (
                "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\n\r\n",
                "unreachable",
                302,
            ),
        ] {
            let told = probe(&at(Some(answer)).await, wait).await.unwrap();
            assert_eq!(
                (&told["status"], &told["httpStatus"]),
                (&json!(status), &json!(code))
            );
        }
        let told = probe(&at(None).await, Duration::from_millis(200)).await;
        let told = told.unwrap();
        assert_eq!(told["status"], "timeout");
        assert_eq!(told["httpStatus"], Value::Null);
    }
}
