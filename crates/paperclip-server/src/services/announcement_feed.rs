//! News of the maker of the program, one card at a time, from a file on
//! their server (P28; TS `services/announcement-feed.ts`,
//! `packages/shared/src/announcements.ts`). Plan:
//! `docs/plans/parity/p28-announcements.md`.
//!
//! Nothing of an instance is sent, and nothing of the file is believed: it is
//! checked before anybody sees it, and so are the picture and the animation.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Url;
use reqwest::header::{ACCEPT, CONTENT_TYPE, ETAG, HeaderValue, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Mutex;

use crate::config::Config;
use crate::ssrf::{guard_remote_endpoint, guarded_request, pinned_client};

pub(crate) const USUAL_FEED: &str = "https://pages.paperclip.ing/announcements/v1/current.json";
const TIME: Duration = Duration::from_secs(3);
const FRESH: Duration = Duration::from_secs(60 * 60);
/// After something went wrong, or when there is no feed.
const PAUSE: Duration = Duration::from_secs(15 * 60);
const MOST_FEED: usize = 64 * 1024;
const MOST_IMAGE: usize = 2 * 1024 * 1024;
const MOST_ANIMATION: usize = 128 * 1024;
const LONGEST_LINK: usize = 2048;
/// Pages that an action may lead to.
const PAGES: [&str; 9] = [
    "/dashboard",
    "/issues",
    "/projects",
    "/agents",
    "/skills",
    "/apps",
    "/routines",
    "/artifacts",
    "/company/settings",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
    External { label: String, url: String },
    Route { label: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Media {
    /// Below the feed, and named by the digest of what is in it.
    path: String,
    alt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Announcement {
    pub id: String,
    eyebrow: String,
    title: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<Media>,
    #[serde(skip_serializing_if = "Option::is_none")]
    animation: Option<Media>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secondary_link: Option<Action>,
    primary_action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum_paperclip_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    #[serde(deserialize_with = "Option::deserialize")]
    announcement: Option<Announcement>,
}

pub(crate) fn is_id(id: &str) -> bool {
    let is_plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    (1..=96).contains(&id.len())
        && !id.starts_with('-')
        && id.bytes().all(|byte| is_plain(byte) || byte == b'-')
}

/// Without the space around it, if it is then no longer than that.
fn is_text(text: &mut String, most: usize) -> bool {
    *text = text.trim().to_owned();
    (1..=most).contains(&text.chars().count())
}

/// The three numbers, and whether it is only on the way to them.
fn version(text: &str) -> Option<([u64; 3], bool)> {
    let text = text.split('+').next()?;
    let (numbers, early) = match text.split_once('-') {
        Some((numbers, _)) => (numbers, true),
        None => (text, false),
    };
    let mut parts = numbers.split('.').map(|part| {
        let is_number = part.bytes().all(|byte| byte.is_ascii_digit());
        part.parse().ok().filter(|_| is_number)
    });
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some((numbers, early))
}

impl Action {
    fn is_right(&mut self) -> bool {
        match self {
            Self::External { label, url } => {
                let is_plain = |url: Url| {
                    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
                };
                let is_link = url.len() <= LONGEST_LINK && Url::parse(url).is_ok_and(is_plain);
                is_link && is_text(label, 48)
            }
            Self::Route { label, path } => PAGES.contains(&path.as_str()) && is_text(label, 48),
        }
    }
}

impl Media {
    fn is_right(&self, endings: &[&str]) -> bool {
        let named = self.path.strip_prefix("assets/");
        let named = named.and_then(|name| name.split_once('.'));
        let is_hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        self.alt.chars().count() <= 200
            && named.is_some_and(|(digest, ending)| {
                digest.len() == 64 && digest.bytes().all(is_hex) && endings.contains(&ending)
            })
    }

    /// As what it must come.
    fn kind(&self) -> &'static str {
        match self.path.rsplit('.').next() {
            Some("png") => "image/png",
            Some("jpg") => "image/jpeg",
            Some("webp") => "image/webp",
            _ => "text/html",
        }
    }
}

impl Announcement {
    fn is_right(&mut self) -> bool {
        let image = self.image.as_ref();
        let is_animated = self.animation.as_mut().is_none_or(|media| {
            image.is_some() && media.is_right(&["html"]) && is_text(&mut media.alt, 200)
        });
        let until = self.expires_at.as_deref();
        let least = self.minimum_paperclip_version.as_deref();
        is_id(&self.id)
            && is_animated
            && image.is_none_or(|media| media.is_right(&["png", "jpg", "webp"]))
            && until.is_none_or(|until| OffsetDateTime::parse(until, &Rfc3339).is_ok())
            && least.is_none_or(|least| !least.contains(['-', '+']) && version(least).is_some())
            && self.secondary_link.as_mut().is_none_or(Action::is_right)
            && self.primary_action.is_right()
            && is_text(&mut self.eyebrow, 48)
            && is_text(&mut self.title, 100)
            && is_text(&mut self.description, 400)
    }

    /// Whether it is for this version, and still.
    fn is_for(&self, installed: &str, now: OffsetDateTime) -> bool {
        let until = self.expires_at.as_deref();
        let until = until.and_then(|until| OffsetDateTime::parse(until, &Rfc3339).ok());
        if until.is_some_and(|until| until <= now) {
            return false;
        }
        let Some(least) = &self.minimum_paperclip_version else {
            return true;
        };
        let (Some((least, _)), Some((installed, early))) = (version(least), version(installed))
        else {
            return false;
        };
        installed > least || (installed == least && !early)
    }
}

/// What is in the file, if all of it is right.
fn read(bytes: &[u8]) -> Option<Option<Announcement>> {
    let mut manifest: Manifest = serde_json::from_slice(bytes).ok()?;
    let is_right = (manifest.announcement.as_mut()).is_none_or(Announcement::is_right);
    (manifest.schema_version == 1 && is_right).then_some(manifest.announcement)
}

const TAGS: [&str; 25] = [
    "html", "head", "body", "style", "div", "span", "p", "br", "strong", "em", "b", "i", "svg",
    "g", "path", "circle", "ellipse", "rect", "line", "polyline", "polygon", "text", "tspan",
    "title", "desc",
];
const ATTRIBUTES: [&str; 30] = [
    "class",
    "id",
    "style",
    "viewbox",
    "xmlns",
    "width",
    "height",
    "x",
    "y",
    "x1",
    "x2",
    "y1",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "d",
    "points",
    "fill",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-dasharray",
    "stroke-dashoffset",
    "opacity",
    "transform",
    "text-anchor",
];

/// Whether a page has nothing but shapes, texts and styles, written plainly.
/// Each `<` must begin a tag that is allowed, so that no reader can find
/// another in it. TS has DOMPurify look, and refuses what that would remove.
fn is_only_visual(page: &str) -> bool {
    let page = page.trim_start_matches('\u{feff}').trim_start();
    let begin = "<!doctype html>";
    let has_type = page
        .get(..begin.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(begin));
    let mut rest = if has_type { &page[begin.len()..] } else { page };
    while let Some((_, tag)) = rest.split_once('<') {
        let Some((after, opens_style)) = after_tag(tag) else {
            return false;
        };
        rest = after;
        if opens_style {
            let Some(end) = end_of_style(rest) else {
                return false;
            };
            rest = end;
        }
    }
    true
}

/// From the end of a style that has begun, if no other tag comes first. A `<`
/// before what cannot begin one compares, as in `(width <= 40em)`.
fn end_of_style(style: &str) -> Option<&str> {
    let compares = |after: &str| after.starts_with([' ', '=']);
    let mut signs = style.match_indices('<');
    let (at, _) = signs.find(|(at, _)| !compares(&style[at + 1..]))?;
    let end = &style[at..];
    let is_end = end.get(..7)?.eq_ignore_ascii_case("</style");
    is_end.then_some(end)
}

/// What follows a tag whose `<` was read, and whether it begins a style.
fn after_tag(tag: &str) -> Option<(&str, bool)> {
    let is_end = tag.starts_with('/');
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name_end = tag.find(|c: char| !c.is_ascii_alphabetic())?;
    let (name, mut rest) = tag.split_at(name_end);
    let is = |known: &&str| known.eq_ignore_ascii_case(name);
    if !TAGS.iter().any(is) {
        return None;
    }
    let opens_style = !is_end && name.eq_ignore_ascii_case("style");
    loop {
        let spaced = rest.trim_start_matches([' ', '\n', '\r', '\t']);
        if let Some(after) = spaced.strip_prefix('>') {
            return Some((after, opens_style));
        }
        if let Some(after) = spaced.strip_prefix("/>") {
            return (!is_end && !opens_style).then_some((after, false));
        }
        if is_end || spaced.len() == rest.len() {
            return None;
        }
        let (name, value) = spaced.split_once('=')?;
        if !ATTRIBUTES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name))
        {
            return None;
        }
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, after) = value[1..].split_once(quote)?;
        if value.contains(['<', '>']) {
            return None;
        }
        rest = after;
    }
}

pub(crate) struct Answer {
    status: u16,
    kind: String,
    mark: Option<HeaderValue>,
    bytes: Vec<u8>,
}

/// Where the files are had from. Tests have one of their own.
#[async_trait]
pub(crate) trait Remote: Send + Sync {
    /// None when it cannot be reached or has more than `most` bytes.
    async fn get(
        &self,
        url: &Url,
        kind: &'static str,
        mark: Option<HeaderValue>,
        most: usize,
    ) -> Option<Answer>;
}

struct Internet;

#[async_trait]
impl Remote for Internet {
    async fn get(
        &self,
        url: &Url,
        kind: &'static str,
        mark: Option<HeaderValue>,
        most: usize,
    ) -> Option<Answer> {
        let mut headers = vec![(ACCEPT, HeaderValue::from_static(kind))];
        headers.extend(mark.map(|mark| (IF_NONE_MATCH, mark)));
        // Never of the network the server is in, wherever that is.
        let place = guard_remote_endpoint(url.as_str(), false).await.ok()?;
        let client = pinned_client(&place).ok()?;
        let get = reqwest::Method::GET;
        let answer = guarded_request(&client, get, &place.url, &headers, None, most);
        let (status, headers, bytes) = answer.await.ok()?;
        let kind = headers
            .get(CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok());
        let kind = kind.and_then(|kind| kind.split(';').next());
        Some(Answer {
            status,
            kind: kind.unwrap_or_default().trim().to_owned(),
            mark: headers.get(ETAG).cloned(),
            bytes,
        })
    }
}

/// What was read last, and when to look again.
#[derive(Default)]
struct Checked {
    announcement: Option<Announcement>,
    mark: Option<HeaderValue>,
    is_available: bool,
    next: Option<Instant>,
}

#[derive(Clone)]
pub(crate) struct Asset {
    pub kind: &'static str,
    pub bytes: axum::body::Bytes,
}

/// The one that is kept, by its path. None if it could not be had, until then.
#[derive(Default)]
struct Kept(Option<(String, Result<Asset, Instant>)>);

pub(crate) struct Feed {
    /// None when the operator wants none.
    url: Option<Url>,
    remote: Box<dyn Remote>,
    checked: Mutex<Checked>,
    image: Mutex<Kept>,
    animation: Mutex<Kept>,
}

impl Feed {
    pub fn of(config: &Config) -> Self {
        if !config.announcements_enabled {
            return Self::new(None, Box::new(Internet));
        }
        let url = Url::parse(&config.announcements_feed_url).ok();
        let url = url.filter(|url| {
            let has_login = !url.username().is_empty() || url.password().is_some();
            let is_plain = url.query().is_none() && url.fragment().is_none();
            url.scheme() == "https" && !has_login && is_plain
        });
        if url.is_none() {
            tracing::warn!(
                "PAPERCLIP_ANNOUNCEMENTS_FEED_URL must be an https address without login or query"
            );
        }
        Self::new(url, Box::new(Internet))
    }

    fn new(url: Option<Url>, remote: Box<dyn Remote>) -> Self {
        Self {
            url,
            remote,
            checked: Mutex::default(),
            image: Mutex::default(),
            animation: Mutex::default(),
        }
    }

    /// The one that is shown now. Whoever asks first waits for the feed, and
    /// all others wait for that.
    pub async fn current(&self) -> Option<Announcement> {
        let url = self.url.as_ref()?;
        let mut checked = self.checked.lock().await;
        if checked.next.is_none_or(|next| next <= Instant::now()) {
            let answer = self.ask(url, "application/json", checked.mark.clone(), MOST_FEED);
            let answer = answer.await;
            let mut wait = PAUSE;
            match answer {
                Some(answer) if answer.status == 304 && checked.mark.is_some() => {
                    checked.is_available = true;
                    wait = FRESH;
                }
                // Taken away. What was there must not come back by its mark.
                Some(answer) if answer.status == 404 => {
                    *checked = Checked {
                        is_available: true,
                        ..Checked::default()
                    };
                }
                Some(answer) if answer.status == 200 && answer.kind == "application/json" => {
                    let found = read(&answer.bytes);
                    checked.is_available = found.is_some();
                    if let Some(announcement) = found {
                        checked.announcement = announcement;
                        checked.mark = answer.mark;
                        wait = FRESH;
                    }
                }
                _ => checked.is_available = false,
            }
            if !checked.is_available {
                tracing::warn!("the feed of announcements is not available");
            }
            checked.next = Some(Instant::now() + wait);
        }
        let shown = checked
            .announcement
            .as_ref()
            .filter(|_| checked.is_available);
        let now = OffsetDateTime::now_utc();
        shown
            .filter(|it| it.is_for(env!("CARGO_PKG_VERSION"), now))
            .cloned()
    }

    async fn ask(
        &self,
        url: &Url,
        kind: &'static str,
        mark: Option<HeaderValue>,
        most: usize,
    ) -> Option<Answer> {
        let answer = self.remote.get(url, kind, mark, most);
        tokio::time::timeout(TIME, answer).await.ok()?
    }

    pub async fn image(&self, id: &str) -> Option<Asset> {
        let shown = self.current().await.filter(|shown| shown.id == id)?;
        self.asset(&shown.image?, &self.image, MOST_IMAGE).await
    }

    pub async fn animation(&self, id: &str) -> Option<Asset> {
        let shown = self.current().await.filter(|shown| shown.id == id)?;
        self.asset(&shown.animation?, &self.animation, MOST_ANIMATION)
            .await
    }

    async fn asset(&self, media: &Media, kept: &Mutex<Kept>, most: usize) -> Option<Asset> {
        let mut kept = kept.lock().await;
        match &kept.0 {
            Some((path, Ok(asset))) if *path == media.path => return Some(asset.clone()),
            Some((path, Err(until))) if *path == media.path && *until > Instant::now() => {
                return None;
            }
            _ => {}
        }
        let url = self.url.as_ref()?.join(&media.path).ok()?;
        let answer = self.ask(&url, media.kind(), None, most).await;
        let asset = answer.and_then(|answer| checked_asset(media, answer));
        let result = asset.clone().ok_or_else(|| Instant::now() + PAUSE);
        kept.0 = Some((media.path.clone(), result));
        asset
    }
}

/// What came, if it is what the feed named.
fn checked_asset(media: &Media, answer: Answer) -> Option<Asset> {
    let kind = media.kind();
    if answer.status != 200 || answer.kind != kind {
        return None;
    }
    let digest = Sha256::digest(&answer.bytes);
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if !media.path.starts_with(&format!("assets/{digest}.")) {
        return None;
    }
    if kind == "text/html" {
        let page = std::str::from_utf8(&answer.bytes).ok()?;
        if page.is_empty() || !is_only_visual(page) {
            return None;
        }
    }
    Some(Asset {
        kind,
        bytes: answer.bytes.into(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as SyncMutex};

    const PAGE: &str = "<!doctype html>\n<html><head><style>@keyframes a{to{opacity:.5}}\
                        .b>i{animation:a 2s}</style></head><body><div class='b'>One &lt; two\
                        <svg viewBox=\"0 0 1 1\"><circle cx=\"5\" cy='5' r='3' /></svg><br>\
                        </div></body></html>";

    #[derive(Default)]
    struct Shelved {
        /// By path: the status, the type and the bytes.
        files: HashMap<String, (u16, &'static str, Vec<u8>)>,
        asked: Vec<String>,
    }

    /// What is at each path, and what was asked for.
    #[derive(Default, Clone)]
    pub(crate) struct Shelf(Arc<SyncMutex<Shelved>>);

    impl Shelf {
        pub fn put(&self, path: &str, status: u16, kind: &'static str, bytes: &[u8]) {
            let mut all = self.0.lock().unwrap();
            let file = (status, kind, bytes.to_vec());
            all.files.insert(path.to_owned(), file);
        }

        fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap().asked)
        }

        pub fn feed(&self) -> Feed {
            let url = Url::parse("https://news.test/v1/current.json").unwrap();
            Feed::new(Some(url), Box::new(self.clone()))
        }

        /// Announce this, with a picture and an animation.
        pub fn announce(&self, id: &str) -> Value {
            let digest = |bytes: &[u8]| {
                let digest = Sha256::digest(bytes);
                digest
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            };
            let image = format!("assets/{}.png", digest(b"picture"));
            let animation = format!("assets/{}.html", digest(PAGE.as_bytes()));
            self.put(&format!("/v1/{image}"), 200, "image/png", b"picture");
            self.put(
                &format!("/v1/{animation}"),
                200,
                "text/html",
                PAGE.as_bytes(),
            );
            let shown = json!({
                "id": id, "eyebrow": "New", "title": " Teams ", "description": "More.",
                "image": { "path": image, "alt": "" },
                "animation": { "path": animation, "alt": "Moves" },
                "primaryAction": { "kind": "route", "label": "Look", "path": "/agents" },
                "secondaryLink": {
                    "kind": "external", "label": "More", "url": "https://x.test/a",
                },
            });
            self.tell(&shown);
            shown
        }

        pub fn tell(&self, shown: &Value) {
            let feed = json!({ "schemaVersion": 1, "announcement": shown }).to_string();
            self.put("/v1/current.json", 200, "application/json", feed.as_bytes());
        }
    }

    #[async_trait]
    impl Remote for Shelf {
        async fn get(
            &self,
            url: &Url,
            _: &'static str,
            mark: Option<HeaderValue>,
            most: usize,
        ) -> Option<Answer> {
            let mut all = self.0.lock().unwrap();
            all.asked.push(url.path().to_owned());
            let (status, kind, bytes) = all.files.get(url.path())?;
            let is_known = mark.is_some_and(|mark| mark.as_bytes() == b"\"1\"") && *status == 200;
            (bytes.len() <= most).then(|| Answer {
                status: if is_known { 304 } else { *status },
                kind: (*kind).to_owned(),
                mark: Some(HeaderValue::from_static("\"1\"")),
                bytes: bytes.clone(),
            })
        }
    }

    impl Feed {
        async fn is_old(&self) {
            self.checked.lock().await.next = None;
        }
    }

    #[tokio::test]
    async fn a_card_is_read_once_in_an_hour() {
        let shelf = Shelf::default();
        let feed = shelf.feed();
        assert_eq!(feed.current().await, None);
        assert_eq!(shelf.asked().len(), 1);
        let mut told = shelf.announce("teams");
        assert_eq!(feed.current().await, None);
        assert!(shelf.asked().is_empty());
        feed.is_old().await;
        let shown = feed.current().await.unwrap();
        told["title"] = json!("Teams");
        assert_eq!(json!(shown), told);
        assert_eq!(feed.current().await, Some(shown.clone()));

        assert_eq!(
            feed.image("teams").await.unwrap().bytes.as_ref(),
            b"picture"
        );
        assert_eq!(feed.animation("teams").await.unwrap().bytes, PAGE);
        assert!(feed.image("other").await.is_none());
        assert!(feed.image("teams").await.is_some());
        assert_eq!(shelf.asked().len(), 3);

        // It did not change.
        feed.is_old().await;
        assert_eq!(feed.current().await, Some(shown));
        assert_eq!(shelf.asked().len(), 1);
        for (status, kind, bytes) in [
            (500, "application/json", "{}"),
            (404, "text/html", ""),
            (200, "text/html", "{}"),
        ] {
            shelf.put("/v1/current.json", status, kind, bytes.as_bytes());
            feed.checked.lock().await.mark = None;
            feed.is_old().await;
            assert_eq!(feed.current().await, None, "{status}");
        }
        let none = Feed::new(None, Box::new(shelf.clone()));
        shelf.asked();
        assert_eq!(none.current().await, None);
        assert!(shelf.asked().is_empty());
    }

    #[tokio::test]
    async fn a_feed_is_on_the_internet() {
        let feed = |address: &str, enabled: &str| {
            let config = Config::from_getter(|name| match name {
                "PAPERCLIP_ANNOUNCEMENTS_FEED_URL" => Some(address.to_owned()),
                "PAPERCLIP_ANNOUNCEMENTS_ENABLED" => Some(enabled.to_owned()),
                _ => None,
            });
            Feed::of(&config.unwrap()).url.map(String::from)
        };
        assert_eq!(feed("", "").as_deref(), Some(USUAL_FEED));
        let other = "https://news.test/a.json";
        assert_eq!(feed(other, "true").as_deref(), Some(other));
        assert_eq!(feed(other, "false"), None);
        for wrong in [
            "http://news.test/a.json",
            "https://a@news.test/a.json",
            "https://news.test/a.json?a=1",
            "news",
        ] {
            assert_eq!(feed(wrong, ""), None, "{wrong}");
        }
        // Nobody comes to a place in the network of the server.
        let inside = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = inside.local_addr().unwrap().port();
        let url = Url::parse(&format!("https://127.0.0.1:{port}/a.json")).unwrap();
        let answer = Internet.get(&url, "application/json", None, 1).await;
        assert!(answer.is_none());
        let visit = tokio::time::timeout(Duration::from_millis(200), inside.accept());
        assert!(visit.await.is_err());
    }

    #[tokio::test]
    async fn an_asset_must_be_what_the_feed_named() {
        let shelf = Shelf::default();
        let told = shelf.announce("teams");
        let path = format!("/v1/{}", told["image"]["path"].as_str().unwrap());
        for (status, kind, bytes) in [
            (200, "image/png", b"another".as_slice()),
            (200, "text/html", b"picture"),
            (302, "image/png", b"picture"),
        ] {
            shelf.put(&path, status, kind, bytes);
            let feed = shelf.feed();
            shelf.asked();
            for _ in 0..2 {
                assert!(feed.image("teams").await.is_none());
            }
            // It is not asked for again at once.
            assert_eq!(shelf.asked().len(), 2);
        }
    }

    #[test]
    fn a_wrong_file_is_not_shown() {
        let right = Shelf::default().announce("teams");
        let reads = |shown: &Value| {
            read(
                json!({ "schemaVersion": 1, "announcement": shown })
                    .to_string()
                    .as_bytes(),
            )
        };
        assert!(reads(&right).unwrap().is_some());
        assert_eq!(reads(&Value::Null), Some(None));
        for wrong in [
            r#"{"schemaVersion":2,"announcement":null}"#,
            r#"{"schemaVersion":1}"#,
            "",
        ] {
            assert_eq!(read(wrong.as_bytes()), None, "{wrong}");
        }
        let action = |action: Value| ("primaryAction", action);
        for (field, value) in [
            ("id", json!("Teams")),
            ("id", json!("-a")),
            ("more", json!(1)),
            ("title", json!(" ")),
            ("title", json!("a".repeat(101))),
            ("image", Value::Null),
            ("image", json!({ "path": "assets/../a.png", "alt": "" })),
            (
                "image",
                json!({ "path": format!("assets/{}.svg", "a".repeat(64)), "alt": "" }),
            ),
            ("expiresAt", json!("tomorrow")),
            ("minimumPaperclipVersion", json!("1.2")),
            action(json!({ "kind": "route", "label": "A", "path": "/api/agents" })),
            action(json!({ "kind": "external", "label": "A", "url": "http://x.test" })),
            action(json!({ "kind": "external", "label": "A", "url": "https://a@x.test" })),
            action(json!({ "kind": "external", "label": "A", "url": "javascript:1" })),
            action(json!({ "kind": "route", "label": "A", "path": "/agents", "url": "a" })),
        ] {
            let mut shown = right.clone();
            shown[field] = value.clone();
            assert_eq!(reads(&shown), None, "{field} {value}");
        }
    }

    #[test]
    fn a_card_is_for_some_versions_and_for_some_time() {
        let mut shown = Shelf::default().announce("teams");
        shown["minimumPaperclipVersion"] = json!("1.2.3");
        shown["expiresAt"] = json!("2026-12-25T10:00:00+01:00");
        let shown: Announcement = serde_json::from_value(shown).unwrap();
        let at = |time: &str| OffsetDateTime::parse(time, &Rfc3339).unwrap();
        let before = at("2026-12-25T08:59:59Z");
        for (installed, is_shown) in [
            ("1.2.3", true),
            ("1.10.0", true),
            ("1.2.4-beta.1", true),
            ("1.2.3+build", true),
            ("1.2.3-beta", false),
            ("1.2.2", false),
            ("0.9.9", false),
            ("main", false),
        ] {
            assert_eq!(shown.is_for(installed, before), is_shown, "{installed}");
        }
        assert!(!shown.is_for("1.2.3", at("2026-12-25T09:00:00Z")));
    }

    #[test]
    fn an_animation_has_only_shapes_and_styles() {
        assert!(is_only_visual(PAGE));
        assert!(is_only_visual(
            "<STYLE>@media (1em <= width < 40em){a{}}</STYLE><P\nID='a'\tclass=\"b\">1 > 0</P >"
        ));
        for wrong in [
            "<script>1</script>",
            "<div onclick='1'>a</div>",
            "<a href='https://x.test'>a</a>",
            "<form action='/api'></form>",
            "<meta http-equiv='refresh' content='0'>",
            "<base href='https://x.test'>",
            "<iframe src='a'></iframe>",
            "<img src='a'>",
            "<link rel='stylesheet' href='a'>",
            "<svg><foreignObject></foreignObject></svg>",
            "<svg><a xlink:href='a'></a></svg>",
            "<svg><animate attributeName='href'/></svg>",
            "<div class=a>",
            "<div class='a'id='b'>",
            "<div/onclick='1'>",
            "<div class='<script>'>",
            "<div class>",
            "<!-- a -->",
            "<!doctype html><!doctype html>",
            "<?xml version='1.0'?>",
            "<",
            "< div>",
            "<div",
            "</div class='a'>",
            "<style><i></i></style>",
            "<style>a{}",
            "<style>a < b",
            "<style>a <!-- b</style>",
            "<style/>",
            "<style>a{}</div>",
            "<div\u{b}class='a'>",
        ] {
            assert!(!is_only_visual(wrong), "{wrong}");
        }
    }
}
