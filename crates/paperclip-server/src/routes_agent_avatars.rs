//! The pictures of agents: the drawn characters, which anybody may see, and
//! one that is uploaded instead (P31; TS `routes/agent-avatars.ts`,
//! `routes/agent-profile-avatar.ts`). Plan: `docs/plans/parity/p31-agent-avatars.md`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paperclip_db::agent_avatars::{AVATARS, require_changeable};
use paperclip_db::agent_settings::SettingsChange;
use paperclip_domain::appearance::CHARACTER_VERSION;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_assets::{Upload, doer, stored};
use crate::routes_core::{fetch_agent, path_uuid};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::agent_pictures::{Character, normalized};
use crate::services::authorization::issue_creator;
use crate::services::storage::Storage;

const MOST_UPLOADED: usize = 512 * 1024;
/// A picture as text in JSON.
const MOST_BODY: usize = 1024 * 1024;
const AT_ONCE: usize = 2;
pub(crate) const WAIT: Duration = Duration::from_secs(10);
const RETRY_AFTER: &str = "5";
/// Of drawn pictures, which are made again when they are asked for later.
const MOST_KEPT: usize = 16 * 1024 * 1024;
const PNG: &str = "image/png";

static DRAWS: Semaphore = Semaphore::const_new(AT_ONCE);
/// Those that agents have for a picture do not wait behind other sizes.
static USUAL_DRAWS: Semaphore = Semaphore::const_new(1);
static READS: Semaphore = Semaphore::const_new(AT_ONCE);
static DRAWN: LazyLock<Mutex<HashMap<Character, Arc<Drawn>>>> = LazyLock::new(Mutex::default);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/agent-avatars/{version}/{palette}/{file}", get(drawn))
        .route("/api/companies/{cid}/agents/{id}/avatar", put(change))
        .layer(DefaultBodyLimit::max(MOST_BODY))
}

/// A picture, and the mark that says whether a browser has it.
#[derive(Debug)]
struct Drawn {
    png: Bytes,
    mark: HeaderValue,
}

fn refused(status: StatusCode, why: &str) -> Response {
    let uncached = [(header::CACHE_CONTROL, "no-store")];
    (status, uncached, Json(json!({ "error": why }))).into_response()
}

/// To try again shortly.
pub(crate) fn busy(why: &str) -> Response {
    let mut answer = refused(StatusCode::SERVICE_UNAVAILABLE, why);
    let after = HeaderValue::from_static(RETRY_AFTER);
    answer.headers_mut().insert(header::RETRY_AFTER, after);
    answer
}

/// Which character is asked for, if there is such a one.
fn character(
    (version, palette, file): (&str, &str, &str),
    said: &HashMap<String, String>,
) -> Option<Character> {
    let known = ["size", "scale", "view", "background"];
    if version != CHARACTER_VERSION || !said.keys().all(|key| known.contains(&key.as_str())) {
        return None;
    }
    let one_of = |key: &str, usual: &str, other: &str| match said.get(key) {
        None => Some(false),
        Some(value) if value == usual => Some(false),
        Some(value) if value == other => Some(true),
        Some(_) => None,
    };
    let size = said.get("size").map_or("512", String::as_str);
    let is_number = size.bytes().all(|byte| byte.is_ascii_digit());
    let size = size.parse().ok().filter(|_| is_number)?;
    let scale = if one_of("scale", "1", "2")? { 2 } else { 1 };
    let one = Character::new(palette, file.strip_suffix(".png")?, size, scale)?;
    Some(
        one.portrait(one_of("view", "front", "portrait")?)
            .dark(one_of("background", "transparent", "paperclip-dark")?),
    )
}

/// Draw a character, or take it from those that were drawn lately. None when
/// too many others are waited for.
async fn picture_of(character: Character) -> Option<Arc<Drawn>> {
    let kept = || DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let known = |kept: &HashMap<Character, Arc<Drawn>>| kept.get(&character).cloned();
    if let Some(drawn) = known(&kept()) {
        return Some(drawn);
    }
    let draws = match character.is_usual() {
        true => &USUAL_DRAWS,
        false => &DRAWS,
    };
    let turn = tokio::time::timeout(WAIT, draws.acquire()).await;
    let turn = turn.ok()?.ok()?;
    // Somebody else may have waited for the same one.
    if let Some(drawn) = known(&kept()) {
        return Some(drawn);
    }
    let png = blocking(move || {
        let _turn = turn;
        let png = character.draw();
        png.ok_or_else(|| ApiError::internal("a character of an agent was not drawn"))
    });
    let png = match png.await {
        Ok(png) => Bytes::from(png),
        Err(err) => {
            tracing::error!(%err, ?character, "no picture of a character");
            return None;
        }
    };
    let digest = Sha256::digest(&png);
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let mark = HeaderValue::from_str(&format!("\"{digest}\"")).ok()?;
    let drawn = Arc::new(Drawn { png, mark });
    let mut kept = kept();
    let size: usize = kept.values().map(|drawn| drawn.png.len()).sum();
    if size + drawn.png.len() > MOST_KEPT {
        kept.retain(|character, _| character.is_usual());
    }
    kept.insert(character, drawn.clone());
    Some(drawn)
}

/// Only presets that are the same everywhere, so it is for anybody.
async fn drawn(
    Path((version, palette, file)): Path<(String, String, String)>,
    Query(said): Query<HashMap<String, String>>,
    sent: HeaderMap,
) -> Response {
    let Some(character) = character((&version, &palette, &file), &said) else {
        let why = "Unsupported avatar version, palette, pose, size, or scale";
        return refused(StatusCode::BAD_REQUEST, why);
    };
    let Some(drawn) = picture_of(character).await else {
        return busy("Avatar temporarily unavailable");
    };
    let mut headers = HeaderMap::new();
    let forever = "public, max-age=31536000, immutable";
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(forever));
    headers.insert(header::ETAG, drawn.mark.clone());
    let nosniff = HeaderValue::from_static("nosniff");
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, nosniff);
    let has = sent.get(header::IF_NONE_MATCH);
    let has = has.and_then(|has| has.to_str().ok()).unwrap_or_default();
    let is_there = has.split(',').map(str::trim).any(|has| {
        let has = has.strip_prefix("W/").unwrap_or(has);
        has == "*" || has.as_bytes() == drawn.mark.as_bytes()
    });
    if is_there {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(PNG));
    (headers, drawn.png.clone()).into_response()
}

/// The bytes that were sent, or none to have the character back.
fn sent_picture(body: &Value) -> Result<Option<Vec<u8>>, ApiError> {
    let wrong = || {
        ApiError::validation("Avatar must contain at most 512 KiB of base64-encoded image bytes")
    };
    let fields = body.as_object().filter(|fields| fields.len() == 1);
    let said = fields.and_then(|fields| fields.get("imageBase64"));
    let said = match said.ok_or_else(wrong)? {
        Value::Null => return Ok(None),
        said => said.as_str().ok_or_else(wrong)?,
    };
    let bytes = STANDARD.decode(said).map_err(|_| wrong())?;
    let is_right = !bytes.is_empty() && bytes.len() <= MOST_UPLOADED;
    is_right.then_some(Some(bytes)).ok_or_else(wrong)
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, agent)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (company, agent) = (path_uuid(&company)?, path_uuid(&agent)?);
    actor.require_company(company)?;
    match &actor {
        Actor::Agent { agent_id, .. } if *agent_id == agent => {}
        Actor::Agent { .. } => {
            return Err(ApiError::forbidden(
                "Agents can update only their own avatar",
            ));
        }
        _ => assert_company_permission(&state, &actor, company, "agents:configure").await?,
    }
    let found = fetch_agent(&state.store, agent).await?;
    if found.company_id != company {
        return Err(ApiError::not_found("Agent not found"));
    }
    require_changeable(found.status.as_str())?;
    let sent = sent_picture(&body)?;
    let saved = to_the_end(async move { save(&state, &actor, (company, agent), sent).await });
    Ok(Json(saved.await?))
}

async fn save(
    state: &AppState,
    actor: &Actor,
    at: (Uuid, Uuid),
    sent: Option<Vec<u8>>,
) -> Result<Value, ApiError> {
    let (company, agent) = at;
    let picture = match sent {
        None => None,
        Some(bytes) => {
            let turn = READS.acquire().await;
            let turn = turn.map_err(|err| ApiError::internal(err.to_string()))?;
            // Made anew, so that nothing else is in it.
            let png = blocking(move || {
                let _turn = turn;
                Ok(normalized(&bytes))
            });
            let png = png.await?.ok_or_else(|| {
                ApiError::validation(
                    "Use a valid static PNG, JPEG, or WebP image with at most 16 megapixels",
                )
            })?;
            let file = Upload {
                name: Some("avatar.png".to_owned()),
                kind: PNG.to_owned(),
                bytes: png,
                fields: HashMap::new(),
            };
            let space = format!("{AVATARS}/{agent}");
            let mut picture = stored(state, actor, company, &space, file).await?;
            // It is the agent's, whoever chose it.
            picture.created_by_agent_id = Some(agent.to_string());
            Some(picture)
        }
    };
    let change = SettingsChange {
        by: issue_creator(actor),
        source: Some("avatar-upload"),
        ..SettingsChange::default()
    };
    let by = doer(actor);
    let done = state
        .store
        .set_agent_avatar(at, picture.as_ref(), &by, &change)
        .await;
    let is_kept = matches!(done, Ok((_, true)));
    if let Some(picture) = picture.filter(|_| !is_kept) {
        let storage = Storage::of(&state.config)?;
        storage.forget(company, &picture.object_key).await;
    }
    let (appearance, _) = done?;
    let url = appearance.avatar_url();
    Ok(json!({ "agentId": agent, "appearance": appearance, "avatarUrl": url }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_assets::tests::{asked, told};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::agent_pictures::tests::two_colors;
    use image::ImageFormat;

    impl World {
        async fn pictures(&self, by: &Actor, bytes: Option<&[u8]>) -> Result<Value, ApiError> {
            let body = json!({ "imageBase64": bytes.map(|bytes| STANDARD.encode(bytes)) });
            let at = Path((self.company.to_string(), self.writer.to_string()));
            let answer = change(State(self.state.clone()), by.clone(), at, Json(body)).await;
            answer.map(|answer| answer.0)
        }

        async fn looks_like(&self) -> Value {
            let agent = self.state.store.get_agent(self.writer).await.unwrap();
            let shown = json!(agent);
            assert_eq!(shown["avatarUrl"], agent.appearance.avatar_url());
            shown["appearance"].clone()
        }

        async fn kept_pictures(&self) -> i64 {
            let sql = "SELECT COUNT(*) FROM assets WHERE object_key LIKE '%/agent-avatars/%'";
            let count = sqlx::query_scalar(sql).fetch_one(self.state.store.pool());
            count.await.unwrap()
        }
    }

    fn files_in(folder: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return 0;
        };
        let paths = entries.map(|entry| entry.unwrap().path());
        let count = |path: std::path::PathBuf| match path.is_dir() {
            true => files_in(&path),
            false => 1,
        };
        paths.map(count).sum()
    }

    async fn get_picture(path: &str, has: Option<&str>) -> (u16, HeaderMap, Vec<u8>) {
        let mut said = path.split('?');
        let at: Vec<String> = said.next().unwrap().split('/').map(str::to_owned).collect();
        let [version, palette, file] = at.try_into().unwrap();
        let pairs = said.next().unwrap_or_default().split('&');
        let pairs = pairs.filter_map(|pair| pair.split_once('='));
        let said = pairs.map(|(key, value)| (key.to_owned(), value.to_owned()));
        let mut sent = HeaderMap::new();
        if let Some(has) = has {
            sent.insert(header::IF_NONE_MATCH, has.parse().unwrap());
        }
        let path = Path((version, palette, file));
        told(drawn(path, Query(said.collect()), sent).await).await
    }

    #[tokio::test]
    async fn characters_are_kept_by_browsers() {
        let path = "cap-v1/deep-tide/rest.png?size=64&scale=2";
        let (status, headers, png) = get_picture(path, None).await;
        assert_eq!(status, 200);
        assert_eq!(headers["content-type"], "image/png");
        assert!(png.starts_with(b"\x89PNG"));
        let kept = headers["cache-control"].to_str().unwrap();
        assert!(kept.contains("immutable"), "{kept}");
        let mark = headers["etag"].to_str().unwrap();
        for has in [mark.to_owned(), format!("\"a\", W/{mark}"), "*".to_owned()] {
            let (status, headers, body) = get_picture(path, Some(&has)).await;
            assert_eq!((status, body.len()), (304, 0), "{has}");
            assert_eq!(headers["etag"], mark);
        }
        assert_eq!(get_picture(path, Some("\"a\"")).await.0, 200);
        let other = "cap-v1/muted-dream/working.png?view=portrait&background=paperclip-dark";
        assert_eq!(get_picture(other, None).await.0, 200);
        for wrong in [
            "cap-v2/deep-tide/rest.png",
            "cap-v1/none/rest.png",
            "cap-v1/deep-tide/rest",
            "cap-v1/deep-tide/rest.svg",
            "cap-v1/deep-tide/rest.png?size=17",
            "cap-v1/deep-tide/rest.png?size=+16",
            "cap-v1/deep-tide/rest.png?scale=3",
            "cap-v1/deep-tide/rest.png?more=1",
        ] {
            let (status, headers, _) = get_picture(wrong, None).await;
            assert_eq!(status, 400, "{wrong}");
            assert_eq!(headers["cache-control"], "no-store");
        }
    }

    #[tokio::test]
    async fn nobody_signs_in_for_a_character() {
        let home = std::env::temp_dir().join(format!("paperclip-avatars-{}", Uuid::new_v4()));
        let config = crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some("avatars-test-signing-secret-0123".to_owned()),
            _ => None,
        });
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let app = crate::app(AppState::new(store, config.unwrap()));
        let path = "/api/agent-avatars/cap-v1/deep-tide/rest.png";
        let shown = told(asked(app.clone(), "GET", path, Vec::new()).await).await;
        assert_eq!(shown.0, 200);
        assert_eq!(shown.1["content-type"], PNG);
        let path = format!("/api/companies/{0}/agents/{0}/avatar", Uuid::new_v4());
        let body = json!({ "imageBase64": null }).to_string().into_bytes();
        assert_eq!(asked(app, "PUT", &path, body).await.status(), 401);
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn an_agent_gets_a_picture_and_its_character_back() {
        let w = World::new().await;
        let before = w.looks_like().await;
        assert!(before.get("customAvatarAssetId").is_none());
        let red = two_colors(600, 600, ImageFormat::Jpeg);
        let done = w.pictures(&w.ann, Some(&red)).await.unwrap();
        assert_eq!(id_in(&done["agentId"]), w.writer);
        assert_eq!(done["appearance"]["paletteId"], before["paletteId"]);
        assert_eq!(done["appearance"], w.looks_like().await);
        let asset = id_in(&done["appearance"]["customAvatarAssetId"]);
        assert_eq!(done["avatarUrl"], format!("/api/assets/{asset}/content"));
        let kept = w.state.store.asset(asset).await.unwrap().unwrap();
        assert!(kept.is_avatar_of(w.writer) && !kept.is_logo());
        assert_eq!(kept.created_by_agent_id, Some(w.writer.to_string()));
        // All of the company see it.
        let file = json!({ "assetId": asset });
        assert!(w.fetches(&w.ben, &file, None).await.is_ok());

        // The same once more is nothing new, and the agent may do it too.
        let itself = w.agent_in(None);
        assert_eq!(w.pictures(&itself, Some(&red)).await.unwrap(), done);
        assert_eq!(w.kept_pictures().await, 1);
        let store = &w.state.store;
        let changes = store.agent_revisions(w.writer).await.unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["source"], "avatar-upload");
        assert_eq!(changes[0]["changedKeys"], json!(["appearance"]));

        let done = w.pictures(&itself, None).await.unwrap();
        assert_eq!(done["appearance"], before);
        assert_eq!(w.looks_like().await, before);
        // Its settings can go back to the picture, so that is still there.
        assert_eq!(w.kept_pictures().await, 1);
        let changes = w.state.store.agent_revisions(w.writer).await.unwrap();
        let with = changes.iter().find(|change| {
            change["afterConfig"]["appearance"]["customAvatarAssetId"] == json!(asset)
        });
        let revision = with.unwrap()["id"].as_str().unwrap().to_owned();
        let at = Path((w.writer.to_string(), revision));
        let back = crate::routes_agent_settings::roll_back;
        let _ = back(State(w.state.clone()), w.ann.clone(), at)
            .await
            .unwrap();
        assert_eq!(id_in(&w.looks_like().await["customAvatarAssetId"]), asset);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn not_everybody_chooses_and_not_everything_is_a_picture() {
        let w = World::new().await;
        let red = two_colors(20, 20, ImageFormat::Png);
        assert_eq!(status_of(w.pictures(&w.viewer(), Some(&red)).await), 403);
        assert_eq!(status_of(w.pictures(&Actor::None, Some(&red)).await), 401);
        let mut other = w.agent_in(None);
        if let Actor::Agent { agent_id, .. } = &mut other {
            *agent_id = Uuid::new_v4();
        }
        assert_eq!(status_of(w.pictures(&other, Some(&red)).await), 403);
        let mut foreign = w.agent_in(None);
        if let Actor::Agent { company_id, .. } = &mut foreign {
            *company_id = Uuid::new_v4();
        }
        assert!(w.pictures(&foreign, Some(&red)).await.is_err());
        let large = vec![0; MOST_UPLOADED + 1];
        for wrong in [b"".as_slice(), b"<svg></svg>", &large] {
            assert_eq!(status_of(w.pictures(&w.ann, Some(wrong)).await), 422);
        }
        for wrong in [
            json!({}),
            json!({ "imageBase64": 1 }),
            json!({ "imageBase64": "data:image/png;base64,AAAA" }),
            json!({ "imageBase64": null, "more": 1 }),
        ] {
            assert_eq!(status_of(sent_picture(&wrong)), 422, "{wrong}");
        }
        w.run("UPDATE agents SET status = 'pending_approval'", &[])
            .await;
        assert_eq!(status_of(w.pictures(&w.ann, Some(&red)).await), 409);
        w.run("UPDATE agents SET status = 'idle'", &[]).await;
        w.run("UPDATE companies SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.pictures(&w.ann, Some(&red)).await), 409);
        // And no file is left of it.
        assert_eq!(w.kept_pictures().await, 0);
        let folder = w.state.config.storage_dir.clone().unwrap();
        let folder = folder.join(format!("{}/{AVATARS}/{}", w.company, w.writer));
        assert_eq!(files_in(&folder), 0);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn settings_take_no_picture_of_somebody_else() {
        let w = World::new().await;
        let patches = async |appearance: Value| {
            let body = json!({ "appearance": appearance });
            let at = Path(w.writer.to_string());
            let state = State(w.state.clone());
            crate::routes_core::patch_agent(state, w.ann.clone(), at, Json(body)).await
        };
        let plain = json!({
            "schemaVersion": 1, "characterVersion": "cap-v1", "paletteId": "cherry-pop",
        });
        assert!(patches(plain.clone()).await.is_ok());
        assert_eq!(w.looks_like().await, plain);
        let red = two_colors(20, 20, ImageFormat::Png);
        let own = w.pictures(&w.ann, Some(&red)).await.unwrap();
        let own = own["appearance"].clone();
        assert!(patches(plain.clone()).await.is_ok());
        assert!(patches(own.clone()).await.is_ok());
        assert_eq!(w.looks_like().await, own);

        // A file that was uploaded for something else.
        let png = ("a.png", "image/png", red.as_slice());
        let file = w.puts(&w.ann, None, png).await.unwrap();
        for asset in [file["assetId"].clone(), json!(Uuid::new_v4()), json!("a")] {
            let mut other = plain.clone();
            other["customAvatarAssetId"] = asset;
            assert_eq!(status_of(patches(other).await), 422);
        }
        assert_eq!(status_of(patches(Value::Null).await), 422);
        // Nor does an agent say it of itself, or somebody of a new agent.
        let state = State(w.state.clone());
        let at = Path(w.writer.to_string());
        let body = Json(json!({ "appearance": plain }));
        let by = w.agent_in(None);
        let itself = crate::routes_core::patch_agent(state, by, at, body).await;
        assert!(itself.is_err());
        let hires = async |appearance: &Value| {
            let body = json!({
                "name": "New", "role": "general", "adapterType": "process",
                "appearance": appearance,
            });
            let at = Path(w.company.to_string());
            let state = State(w.state.clone());
            crate::routes_core::create_agent(state, w.ann.clone(), at, Json(body)).await
        };
        assert_eq!(status_of(hires(&own).await), 422);
        let hired = hires(&plain).await.unwrap();
        assert_eq!(hired.1.0["appearance"], plain);
        assert_eq!(w.looks_like().await, own);
        w.clean_disk().await;
    }
}
