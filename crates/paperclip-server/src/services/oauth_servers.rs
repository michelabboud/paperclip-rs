//! Talks to the servers where people sign in to an app (P129, plan
//! `docs/plans/parity/p129-app-sign-in.md`; TS `tool-access/oauth/discovery.ts`,
//! `client.ts`, `provider-errors.ts`).
//!
//! Whatever such a server says is of somebody else: its addresses are checked before
//! a browser or a secret goes there, and its words are never told on.

use std::collections::HashSet;

use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Url;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::routes_cimd::{application_type, is_loopback_hostname};
use crate::routes_tool_gallery::urlencoding_component;
use crate::ssrf;

/// The most of an answer that is read.
const LONGEST_ANSWER: usize = 256 * 1024;
const MOST_REDIRECTS: usize = 5;
/// Of one server, the most places that are looked at for others.
const MOST_PLACES: usize = 12;
const LONGEST_CLIENT_ID: usize = 4096;
const LONGEST_CLIENT_SECRET: usize = 16_384;
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

/// Where somebody signs in to an app, and what its server can do.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Endpoints {
    pub authorization: String,
    pub token: String,
    pub registration: Option<String>,
    /// The document that said so.
    pub metadata: Option<String>,
    pub issuer: Option<String>,
    /// What the token is for.
    pub resource: Option<String>,
    pub scopes: Vec<String>,
    /// It gives a refresh token only to who asks for this.
    pub has_offline_access: bool,
    pub auth_methods: Vec<String>,
    pub grant_types: Vec<String>,
    pub challenge_methods: Vec<String>,
    /// It reads who we are at an address of ours.
    pub reads_client_documents: bool,
    /// It says who it is when somebody comes back from there.
    pub names_itself: bool,
}

/// An app, as it is looked for where to sign in to it.
pub(crate) struct Sought<'a> {
    /// Where its server is.
    pub address: Option<&'a str>,
    /// How it is connected, for a known app.
    pub method: Option<&'a Value>,
    /// What those who manage connections set by hand.
    pub by_hand: Option<&'a Value>,
    /// What the server answers who is not signed in.
    pub challenge: Option<&'a str>,
    /// Somebody registered a client with it by hand.
    pub has_own_client: bool,
    pub may_be_private: bool,
}

/// A client that a server just registered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Registered {
    pub id: String,
    pub secret: Option<String>,
    pub auth: &'static str,
    /// In seconds since 1970, when it ends.
    pub secret_ends: Option<i64>,
}

/// Who we are for a server that gives tokens.
#[derive(Debug, Clone)]
pub(crate) struct Client {
    pub token_url: String,
    pub id: String,
    pub secret: Option<String>,
    /// `none`, `client_secret_basic` or `client_secret_post`.
    pub auth: String,
    pub resource: Option<String>,
    pub may_be_private: bool,
}

#[derive(Clone)]
pub(crate) struct Tokens {
    pub access: String,
    pub refresh: Option<String>,
    /// In seconds from now.
    pub lasts: Option<i64>,
    pub scope: Option<String>,
}

/// Why there is no token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What the server said, if it is one of the words of the standard.
    pub code: Option<&'static str>,
    /// It never got our question.
    pub is_not_begun: bool,
}

/// What a server can say went wrong (RFC 6749, RFC 7591, OpenID Connect), and what
/// is told then.
const SAID: [(&str, &str); 21] = [
    (
        "access_denied",
        "The authorization server denied the request.",
    ),
    ("invalid_request", MALFORMED),
    (
        "invalid_scope",
        "The authorization server rejected the requested permissions.",
    ),
    (
        "server_error",
        "The authorization server reported an internal error. Try again shortly.",
    ),
    (
        "temporarily_unavailable",
        "The authorization server is temporarily unavailable. Try again shortly.",
    ),
    (
        "unauthorized_client",
        "The authorization server refused to authorize Paperclip's OAuth client.",
    ),
    (
        "unsupported_response_type",
        "The authorization server does not support the sign-in flow Paperclip uses.",
    ),
    (
        "invalid_client",
        "The authorization server rejected Paperclip's OAuth client.",
    ),
    (
        "invalid_grant",
        "The authorization server rejected the authorization code or refresh token.",
    ),
    (
        "unsupported_grant_type",
        "The authorization server does not support the grant Paperclip uses.",
    ),
    ("invalid_target", WRONG_TARGET),
    ("invalid_client_metadata", WRONG_DETAILS),
    (
        "invalid_redirect_uri",
        "The authorization server rejected Paperclip's callback URL.",
    ),
    ("invalid_software_statement", WRONG_DETAILS),
    ("unapproved_software_statement", WRONG_DETAILS),
    (
        "account_selection_required",
        "The authorization server needs an account to be selected. Try connecting again.",
    ),
    (
        "consent_required",
        "The authorization server needs consent to be granted. Try connecting again.",
    ),
    ("interaction_required", SIGN_IN_AGAIN),
    ("login_required", SIGN_IN_AGAIN),
    ("invalid_token", SIGN_IN_AGAIN),
    ("insufficient_scope", "More permissions are needed."),
];
const MALFORMED: &str = "The authorization server rejected the request as malformed.";
const WRONG_DETAILS: &str =
    "The authorization server rejected Paperclip's client registration details.";
const WRONG_TARGET: &str = "The authorization server does not give access to this server.";
const SIGN_IN_AGAIN: &str =
    "The authorization server needs to be signed in to. Try connecting again.";

/// The word of the standard for what a server said. Nothing else of it is used.
pub(crate) fn known_error(said: &Value) -> Option<&'static str> {
    let said = said.as_str()?;
    let known = SAID.iter().find(|(code, _)| *code == said);
    known.map(|(code, _)| *code)
}

pub(crate) fn told_of(code: Option<&str>, otherwise: &'static str) -> &'static str {
    let known = SAID.iter().find(|(known, _)| Some(*known) == code);
    known.map_or(otherwise, |(_, told)| told)
}

pub(crate) fn coded(status: StatusCode, code: &str, why: &str) -> ApiError {
    ApiError::detailed(status, why, code, json!({ "code": code }))
}

fn unprocessable(code: &str, why: &str) -> ApiError {
    coded(StatusCode::UNPROCESSABLE_ENTITY, code, why)
}

fn strange(what: &str) -> ApiError {
    let why = format!("OAuth provider returned incompatible dynamic client metadata ({what})");
    coded(StatusCode::BAD_GATEWAY, "oauth_dcr_response_invalid", &why)
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

/// An address that a server gave for signing in (`kind`), if it may be used. A
/// browser is sent there, or a secret.
fn checked(kind: &str, given: &Value, may_be_private: bool) -> Result<Option<String>, ApiError> {
    let Some(given) = given.as_str().map(str::trim).filter(|one| !one.is_empty()) else {
        return Ok(None);
    };
    let no = |why: &str| {
        let label = match kind {
            "authorization" => "sign-in",
            "registration" => "client registration",
            other => other,
        };
        let why = format!("This server's {label} address {why}, so Paperclip stopped.");
        unprocessable(&format!("oauth_{kind}_endpoint_rejected"), &why)
    };
    let url = Url::parse(given).map_err(|_| no("is not a valid URL"))?;
    let host = url.host_str().unwrap_or("");
    let is_here = is_loopback_hostname(host.trim_matches(['[', ']']));
    match url.scheme() {
        _ if host.is_empty() => Err(no("is not a valid URL")),
        "https" | "http" if !url.username().is_empty() || url.password().is_some() => {
            Err(no("hides a different site behind a username"))
        }
        "https" | "http" if url.fragment().is_some() => Err(no("is malformed for sign-in")),
        "https" => Ok(Some(String::from(url))),
        "http" if may_be_private && is_here => Ok(Some(String::from(url))),
        "http" => Err(no("is not secure (https)")),
        _ => Err(no("does not use https")),
    }
}

fn split(address: &str) -> Option<(String, String)> {
    let url = Url::parse(address).ok()?;
    let path = url.path().trim_end_matches('/').to_owned();
    Some((url.origin().ascii_serialization(), path))
}

/// What a token for this server is asked for (RFC 8707): its address, without what
/// can be added to it.
pub(crate) fn resource_of(address: &str) -> Option<String> {
    split(address).map(|(origin, path)| origin + &path)
}

pub(crate) fn is_same_issuer(one: &str, other: &str) -> bool {
    matches!((split(one), split(other)), (Some(one), Some(other)) if one == other)
}

/// Whether a server may ask for tokens for this. It must not name another one.
fn covers(resource: &str, address: &str) -> bool {
    let (Some((origin, path)), Some((server, below))) = (split(resource), split(address)) else {
        return false;
    };
    origin == server && (below == path || below.starts_with(&format!("{path}/")))
}

/// Where a server says how people sign in there (RFC 8414 and OpenID Connect).
fn documents_of(issuer: &str) -> Vec<String> {
    let Some((origin, path)) = split(issuer) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    for name in ["oauth-authorization-server", "openid-configuration"] {
        if !path.is_empty() {
            all.push(format!("{origin}/.well-known/{name}{path}"));
            all.push(format!("{origin}{path}/.well-known/{name}"));
        }
        all.push(format!("{origin}/.well-known/{name}"));
    }
    all
}

/// Where a server says who signs people in for it (RFC 9728).
fn resource_documents_of(address: &str) -> Vec<String> {
    const NAME: &str = "/.well-known/oauth-protected-resource";
    let Some((origin, path)) = split(address) else {
        return Vec::new();
    };
    let mut all = vec![format!("{origin}{NAME}")];
    if !path.is_empty() {
        all.insert(0, format!("{origin}{NAME}{path}"));
    }
    all
}

/// A value that a server gave with its refusal (`WWW-Authenticate`).
fn hint(challenge: &str, name: &str) -> Option<String> {
    let pattern = r#"([A-Za-z_][A-Za-z0-9_-]*)=(?:"([^"]*)"|([^,\s]+))"#;
    let pattern = regex::Regex::new(pattern).ok()?;
    let mut all = pattern.captures_iter(challenge);
    let found = all.find(|one| one[1].eq_ignore_ascii_case(name))?;
    let value = found.get(2).or_else(|| found.get(3))?;
    Some(value.as_str().to_owned())
}

// ---------------------------------------------------------------------------
// Finding out where somebody signs in
// ---------------------------------------------------------------------------

/// Names in a list or a text with spaces.
pub(crate) fn words(value: &Value) -> Vec<String> {
    let all: Vec<&str> = match value {
        Value::Array(all) => all.iter().filter_map(Value::as_str).collect(),
        Value::String(text) => text.split_whitespace().collect(),
        _ => Vec::new(),
    };
    let all = all.into_iter().map(str::trim).filter(|one| !one.is_empty());
    all.map(str::to_owned).collect()
}

fn text_of(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A document, or nothing when there is none to be read.
async fn document(address: &str, may_be_private: bool) -> Option<Value> {
    let accept = [(ACCEPT, HeaderValue::from_static(JSON))];
    let read = ssrf::guarded_fetch_redirects(
        address,
        may_be_private,
        reqwest::Method::GET,
        &accept,
        LONGEST_ANSWER,
        MOST_REDIRECTS,
    );
    let (status, _, body, _) = read.await.ok()?;
    let read: Value = serde_json::from_slice(&body).ok()?;
    ((200..300).contains(&status) && read.is_object()).then_some(read)
}

impl Sought<'_> {
    /// Reads where to sign in out of what a server says of itself.
    fn endpoints_in(&self, said: &Value) -> Result<Option<Endpoints>, ApiError> {
        let at = |kind: &str| checked(kind, &said[format!("{kind}_endpoint")], self.may_be_private);
        let (Some(authorization), Some(token)) = (at("authorization")?, at("token")?) else {
            return Ok(None);
        };
        let scopes = words(&said["scopes_supported"]);
        Ok(Some(Endpoints {
            authorization,
            token,
            registration: at("registration")?,
            metadata: None,
            issuer: text_of(&said["issuer"]),
            resource: None,
            has_offline_access: scopes.iter().any(|one| one == "offline_access"),
            scopes,
            auth_methods: words(&said["token_endpoint_auth_methods_supported"]),
            grant_types: words(&said["grant_types_supported"]),
            challenge_methods: words(&said["code_challenge_methods_supported"]),
            reads_client_documents: said["client_id_metadata_document_supported"] == true,
            names_itself: said["authorization_response_iss_parameter_supported"] == true,
        }))
    }

    /// An address that may not be used is noted, and the next place is looked at.
    fn usable(&self, said: &Value, refused: &mut Vec<ApiError>) -> Option<Endpoints> {
        match self.endpoints_in(said) {
            Ok(found) => found,
            Err(why) => {
                refused.push(why);
                None
            }
        }
    }

    /// What this document leads to.
    async fn read(&self, at: &str, refused: &mut Vec<ApiError>) -> Option<Endpoints> {
        let said = document(at, self.may_be_private).await?;
        if said.get("authorization_endpoint").is_some() {
            let mut own = self.usable(&said, refused)?;
            own.metadata = Some(at.to_owned());
            return Some(own);
        }
        let resource = text_of(&said["resource"]);
        if self.method.is_none()
            && let (Some(resource), Some(address)) = (&resource, self.address)
            && !covers(resource, address)
        {
            refused.push(unprocessable(
                "oauth_resource_mismatch",
                "This server asks for access to a different server, so Paperclip stopped.",
            ));
            return None;
        }
        let mut seen = HashSet::new();
        let places: Vec<(String, String)> = words(&said["authorization_servers"])
            .into_iter()
            .flat_map(|issuer| {
                let all = documents_of(&issuer).into_iter();
                all.map(move |place| (issuer.clone(), place))
            })
            .filter(|(_, place)| seen.insert(place.clone()))
            .take(MOST_PLACES)
            .collect();
        for (issuer, place) in places {
            let Some(theirs) = document(&place, self.may_be_private).await else {
                continue;
            };
            // Only the one that was named speaks for itself (RFC 8414, 3.3).
            let named = text_of(&theirs["issuer"]);
            if (named.as_deref()).is_some_and(|named| !is_same_issuer(named, &issuer)) {
                continue;
            }
            let Some(mut found) = self.usable(&theirs, refused) else {
                continue;
            };
            found.metadata = Some(at.to_owned());
            found.issuer = Some(named.unwrap_or(issuer));
            found.resource = resource;
            // All that a server knows is more than this app needs.
            found.scopes = words(&said["scopes_supported"]);
            return Some(found);
        }
        None
    }

    fn set_by_hand(&self) -> Result<Option<Endpoints>, ApiError> {
        let Some(set) = self.by_hand else {
            return Ok(None);
        };
        // What was found before is looked for again, as it can change.
        if set["endpointsFound"] == true {
            return Ok(None);
        }
        let at = |kind: &str| checked(kind, &set[format!("{kind}Url")], self.may_be_private);
        let (Some(authorization), Some(token)) = (at("authorization")?, at("token")?) else {
            return Ok(None);
        };
        let scopes = match &set["scopes"] {
            Value::Null => words(&set["scope"]),
            scopes => words(scopes),
        };
        Ok(Some(Endpoints {
            authorization,
            token,
            registration: at("registration")?,
            metadata: text_of(&set["metadataUrl"]),
            issuer: text_of(&set["issuer"]),
            resource: text_of(&set["resource"]).or_else(|| self.address.and_then(resource_of)),
            scopes,
            has_offline_access: set["offlineAccessSupported"] == true,
            auth_methods: words(&set["tokenEndpointAuthMethodsSupported"]),
            grant_types: words(&set["grantTypesSupported"]),
            challenge_methods: words(&set["codeChallengeMethodsSupported"]),
            reads_client_documents: set["clientIdMetadataDocumentSupported"] == true,
            names_itself: set["issParameterSupported"] == true,
        }))
    }

    /// Finds out where somebody signs in to the app.
    pub(crate) async fn find(&self) -> Result<Endpoints, ApiError> {
        let mut refused = Vec::new();
        let fixed = |name: &str| {
            self.method
                .map_or(&Value::Null, |one| &one["defaults"][name])
        };
        if let Some(at) = fixed("discoveryUrl").as_str() {
            return self.read(at, &mut refused).await.ok_or_else(|| {
                coded(
                    StatusCode::BAD_GATEWAY,
                    "oauth_metadata_failed",
                    "OAuth provider metadata could not be loaded",
                )
            });
        }
        if let Some(set) = self.set_by_hand()? {
            return Ok(set);
        }
        let registers = self.method.is_some_and(|method| {
            words(&method["ownershipModes"])
                .iter()
                .any(|one| one == "dcr")
        });
        let known = checked(
            "authorization",
            fixed("authorizationEndpoint"),
            self.may_be_private,
        )?
        .zip(checked(
            "token",
            fixed("tokenEndpoint"),
            self.may_be_private,
        )?)
        .map(|(authorization, token)| Endpoints {
            authorization,
            token,
            metadata: text_of(fixed("metadataUrl")),
            ..Endpoints::default()
        });
        // These are for a client that was registered by hand. Others go where the
        // server of the app says.
        if let Some(known) = &known
            && (!registers || self.has_own_client)
        {
            return Ok(known.clone());
        }
        let is_remote = (self.method).is_none_or(|method| method["transport"] == "mcp_remote");
        if let Some(address) = self.address.filter(|_| is_remote) {
            let named = self
                .challenge
                .and_then(|said| hint(said, "resource_metadata"));
            let mut places: Vec<String> = named.into_iter().collect();
            places.extend(resource_documents_of(address));
            // It can sign people in itself.
            places.extend(documents_of(address));
            let mut seen = HashSet::new();
            places.retain(|place| seen.insert(place.clone()));
            for place in places {
                let Some(mut found) = self.read(&place, &mut refused).await else {
                    continue;
                };
                if found.resource.is_none() {
                    found.resource = resource_of(address);
                }
                if let Some(wanted) = self.challenge.and_then(|said| hint(said, "scope")) {
                    found.scopes = words(&json!(wanted));
                }
                return Ok(found);
            }
        }
        if let Some(at) = fixed("metadataUrl").as_str()
            && let Some(found) = self.read(at, &mut refused).await
        {
            return Ok(found);
        }
        if let Some(known) = known {
            return Ok(known);
        }
        Err(refused.into_iter().next().unwrap_or_else(|| {
            unprocessable(
                "oauth_not_advertised",
                "This app connection does not advertise OAuth sign in",
            )
        }))
    }
}

// ---------------------------------------------------------------------------
// Clients and tokens
// ---------------------------------------------------------------------------

/// Sends something. `Err` says whether the server never got it.
async fn send(
    address: &str,
    content: &'static str,
    signed: Option<HeaderValue>,
    body: String,
    may_be_private: bool,
) -> Result<(u16, Value), bool> {
    let endpoint = ssrf::guard_remote_endpoint(address, may_be_private).await;
    let endpoint = endpoint.map_err(|_| true)?;
    let client = ssrf::pinned_client(&endpoint).map_err(|_| true)?;
    let mut request = client
        .post(endpoint.url.clone())
        .header(ACCEPT, JSON)
        .header(CONTENT_TYPE, content)
        .body(body);
    if let Some(signed) = signed {
        request = request.header(AUTHORIZATION, signed);
    }
    let mut answer = request.send().await.map_err(|err| err.is_connect())?;
    let status = answer.status().as_u16();
    let mut read = Vec::new();
    while let Some(part) = answer.chunk().await.map_err(|_| false)? {
        if part.len() > LONGEST_ANSWER.saturating_sub(read.len()) {
            return Err(false);
        }
        read.extend_from_slice(&part);
    }
    Ok((status, serde_json::from_slice(&read).unwrap_or(Value::Null)))
}

fn auth_to_register(offered: &[String]) -> Result<&'static str, ApiError> {
    if offered.is_empty() || offered.iter().any(|one| one == "none") {
        return Ok("none");
    }
    // Some servers offer both and mean the first.
    let known = offered.iter().find_map(|one| match one.as_str() {
        "client_secret_basic" => Some("client_secret_basic"),
        "client_secret_post" => Some("client_secret_post"),
        _ => None,
    });
    known.ok_or_else(|| {
        unprocessable(
            "oauth_dcr_client_auth_unsupported",
            "OAuth provider does not support a compatible dynamic client authentication method",
        )
    })
}

/// Registers us with a server, for coming back to this address.
pub(crate) async fn register(
    at: &Endpoints,
    back_to: &str,
    may_be_private: bool,
) -> Result<Registered, ApiError> {
    let Some(address) = &at.registration else {
        return Err(unprocessable(
            "oauth_dcr_not_supported",
            "OAuth provider does not advertise dynamic client registration",
        ));
    };
    if !at.challenge_methods.is_empty() && !at.challenge_methods.iter().any(|one| one == "S256") {
        return Err(unprocessable(
            "oauth_pkce_s256_required",
            "OAuth provider does not support the required PKCE S256 method",
        ));
    }
    let auth = auth_to_register(&at.auth_methods)?;
    let host = Url::parse(back_to).ok();
    let host = host.as_ref().and_then(Url::host_str).unwrap_or("");
    // Some servers take only letters, digits, hyphens and spaces.
    let host: String = host
        .split(|sign: char| !sign.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let mut grants = vec!["authorization_code"];
    if at.grant_types.is_empty() || at.grant_types.iter().any(|one| one == "refresh_token") {
        grants.push("refresh_token");
    }
    let asked = json!({
        "client_name": format!("Paperclip {host}"),
        "redirect_uris": [back_to],
        "grant_types": grants,
        "response_types": ["code"],
        "token_endpoint_auth_method": auth,
        "application_type": application_type(back_to),
    });
    let answer = send(address, JSON, None, asked.to_string(), may_be_private).await;
    let failed = |code: Option<&str>| {
        coded(
            StatusCode::BAD_GATEWAY,
            "oauth_dynamic_client_registration_failed",
            told_of(code, "OAuth dynamic client registration failed"),
        )
    };
    let (status, said) = answer.map_err(|_| failed(None))?;
    if !(200..300).contains(&status) {
        return Err(failed(known_error(&said["error"])));
    }
    registered_in(&said, &asked, auth)
}

/// Whether a server registered what it was asked for.
fn registered_in(said: &Value, asked: &Value, auth: &'static str) -> Result<Registered, ApiError> {
    let text = |name: &str, longest: usize| match &said[name] {
        Value::Null => Ok(None),
        Value::String(text) if text.is_empty() && name == "client_secret" => Ok(None),
        Value::String(text) if !text.is_empty() && text.len() <= longest => Ok(Some(text.clone())),
        _ => Err(strange(name)),
    };
    let id = text("client_id", LONGEST_CLIENT_ID)?.filter(|id| id.trim() == id);
    let id = id.ok_or_else(|| strange("client_id"))?;
    let secret = text("client_secret", LONGEST_CLIENT_SECRET)?;
    if auth != "none" && secret.is_none() {
        return Err(strange("client_secret"));
    }
    for name in ["redirect_uris", "grant_types", "response_types"] {
        let registered = match &said[name] {
            // Not all say again what they took.
            Value::Null if name != "redirect_uris" => continue,
            registered => words(registered),
        };
        if !words(&asked[name])
            .iter()
            .all(|one| registered.contains(one))
        {
            return Err(strange(name));
        }
    }
    let method = &said["token_endpoint_auth_method"];
    if !method.is_null() && method != auth {
        return Err(strange("token_endpoint_auth_method"));
    }
    let ends = match &said["client_secret_expires_at"] {
        Value::Null => None,
        ends => Some(
            (ends.as_i64().filter(|ends| *ends >= 0))
                .ok_or_else(|| strange("client_secret_expires_at"))?,
        ),
    };
    // 0 is for never.
    let ends = ends.filter(|ends| *ends > 0);
    if ends.is_some() && secret.is_none() {
        return Err(strange("client_secret_expires_at"));
    }
    Ok(Registered {
        id,
        secret,
        auth,
        secret_ends: ends,
    })
}

/// How a client says who it is, when nobody noted it.
pub(crate) fn auth_of(noted: &Value, offered: &[String], has_secret: bool) -> String {
    const KNOWN: [&str; 3] = ["none", "client_secret_basic", "client_secret_post"];
    if let Some(noted) = noted.as_str().filter(|noted| KNOWN.contains(noted)) {
        return noted.to_owned();
    }
    let basic = offered.iter().any(|one| one == "client_secret_basic");
    let auth = match has_secret {
        true if basic => "client_secret_basic",
        true => "client_secret_post",
        false => "none",
    };
    auth.to_owned()
}

impl Client {
    /// Gives a code that somebody brought back, for the tokens.
    pub(crate) async fn exchange(
        &self,
        code: &str,
        back_to: &str,
        verifier: &str,
    ) -> Result<Tokens, Refusal> {
        let asked = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", back_to),
            ("code_verifier", verifier),
        ];
        self.ask(&asked).await
    }

    pub(crate) async fn renew(&self, refresh: &str) -> Result<Tokens, Refusal> {
        let asked = [("grant_type", "refresh_token"), ("refresh_token", refresh)];
        self.ask(&asked).await
    }

    async fn ask(&self, asked: &[(&str, &str)]) -> Result<Tokens, Refusal> {
        let not_begun = Refusal {
            code: None,
            is_not_begun: true,
        };
        // It is of a server, and can be from before addresses were checked.
        let address = checked("token", &json!(self.token_url), self.may_be_private);
        let address = address.ok().flatten().ok_or(not_begun)?;
        let mut asked = asked.to_vec();
        let mut signed = None;
        match (self.auth.as_str(), &self.secret) {
            ("client_secret_basic", Some(secret)) => {
                let (id, secret) = (form(&self.id), form(secret));
                let value = format!("Basic {}", BASE64.encode(format!("{id}:{secret}")));
                let mut value = HeaderValue::from_str(&value).map_err(|_| not_begun)?;
                value.set_sensitive(true);
                signed = Some(value);
            }
            ("client_secret_post", Some(secret)) => {
                asked.push(("client_id", self.id.as_str()));
                asked.push(("client_secret", secret.as_str()));
            }
            ("none", _) => asked.push(("client_id", self.id.as_str())),
            _ => return Err(not_begun),
        }
        if let Some(resource) = &self.resource {
            asked.push(("resource", resource.as_str()));
        }
        let body: Vec<_> = asked
            .iter()
            .map(|(name, value)| format!("{name}={}", form(value)))
            .collect();
        let answer = send(&address, FORM, signed, body.join("&"), self.may_be_private);
        let (status, said) = answer.await.map_err(|is_not_begun| Refusal {
            code: None,
            is_not_begun,
        })?;
        let access = text_of(&said["access_token"]);
        match access.filter(|_| (200..300).contains(&status) && said["ok"] != false) {
            Some(access) => Ok(tokens_in(&said, access)),
            None => Err(Refusal {
                code: known_error(&said["error"]),
                is_not_begun: false,
            }),
        }
    }
}

fn form(text: &str) -> String {
    urlencoding_component(text)
}

fn tokens_in(said: &Value, access: String) -> Tokens {
    /// Nobody lets somebody be signed in for longer.
    const LONGEST: f64 = 10.0 * 365.0 * 86_400.0;
    // Some write the number as a text.
    let lasts = match &said["expires_in"] {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_f64(),
    };
    let lasts = lasts.filter(|lasts: &f64| lasts.is_finite() && *lasts > 0.0);
    Tokens {
        access,
        refresh: text_of(&said["refresh_token"]),
        lasts: lasts.map(|lasts| lasts.min(LONGEST) as i64),
        scope: text_of(&said["scope"]),
    }
}

/// What a sign-in may do, and whether the app said so. It need not say it when it is
/// what was asked for (RFC 6749, 5.1).
pub(crate) fn granted(scope: Option<&str>, asked: &[String]) -> Map<String, Value> {
    let said = scope.map(|scope| words(&json!(scope))).unwrap_or_default();
    let mut about = Map::new();
    let (scopes, source) = match said.is_empty() {
        true => (asked.to_vec(), "requested_fallback"),
        false => (said, "provider"),
    };
    let more: Vec<_> = scopes
        .iter()
        .filter(|one| !asked.is_empty() && !asked.contains(one))
        .cloned()
        .collect();
    about.insert("scopes".to_owned(), json!(scopes));
    about.insert("scopeSource".to_owned(), json!(source));
    about.insert("unrequestedScopes".to_owned(), json!(more));
    about
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_of_a_server_is_looked_at_before_it_is_used() {
        for (address, may_be_private, may) in [
            ("https://a.test/authorize?x=1", false, true),
            ("http://a.test/authorize", true, false),
            ("http://127.0.0.1:9/authorize", true, true),
            ("http://127.0.0.1:9/authorize", false, false),
            ("https://real.test@evil.test/", false, false),
            ("https://a.test/#b", false, false),
            ("javascript:alert(1)", true, false),
            ("data:text/html,x", true, false),
            ("not one", true, false),
        ] {
            let found = checked("authorization", &json!(address), may_be_private);
            assert_eq!(found.is_ok(), may, "{address}");
        }
        assert_eq!(checked("token", &Value::Null, true).unwrap(), None);
    }

    #[test]
    fn a_server_speaks_only_for_itself() {
        let server = "https://a.test/one/mcp";
        for (resource, may) in [
            ("https://a.test/one/mcp", true),
            ("https://a.test/one/mcp/", true),
            ("https://a.test/one", true),
            ("https://a.test", true),
            ("https://a.test/on", false),
            ("https://a.test/two", false),
            ("https://b.test/one/mcp", false),
            ("http://a.test/one/mcp", false),
        ] {
            assert_eq!(covers(resource, server), may, "{resource}");
        }
        assert!(is_same_issuer("https://a.test/", "https://a.test"));
        assert!(!is_same_issuer("https://a.test/one", "https://a.test"));
        assert_eq!(
            resource_of("https://a.test/mcp/?key=1#x").as_deref(),
            Some("https://a.test/mcp")
        );
    }

    #[test]
    fn it_is_looked_for_at_the_path_first() {
        assert_eq!(
            documents_of("https://a.test/one/")[..3],
            [
                "https://a.test/.well-known/oauth-authorization-server/one",
                "https://a.test/one/.well-known/oauth-authorization-server",
                "https://a.test/.well-known/oauth-authorization-server",
            ]
        );
        assert_eq!(
            resource_documents_of("https://a.test/mcp"),
            [
                "https://a.test/.well-known/oauth-protected-resource/mcp",
                "https://a.test/.well-known/oauth-protected-resource",
            ]
        );
        let said =
            r#"Bearer error="invalid_token", resource_metadata="https://a.test/x", scope="a b""#;
        let place = hint(said, "resource_metadata");
        assert_eq!(place.as_deref(), Some("https://a.test/x"));
        assert_eq!(hint(said, "scope").as_deref(), Some("a b"));
        assert_eq!(hint(said, "other"), None);
    }

    #[test]
    fn a_server_registers_what_it_was_asked_for() {
        let asked = json!({
            "redirect_uris": ["https://p.test/back"], "grant_types": ["authorization_code"],
            "response_types": ["code"],
        });
        let good = json!({ "client_id": "one", "redirect_uris": ["https://p.test/back"] });
        let with = |name: &str, value: Value| {
            let mut said = good.clone();
            said[name] = value;
            registered_in(&said, &asked, "none")
        };
        assert_eq!(with("client_secret", json!("")).unwrap().secret, None);
        let zero = with("client_secret_expires_at", json!(0)).unwrap();
        assert_eq!(zero.secret_ends, None);
        let more = json!(["authorization_code", "device"]);
        assert!(with("grant_types", more).is_ok());
        for (name, value) in [
            ("client_id", json!(" one")),
            ("client_id", json!(1)),
            ("redirect_uris", json!(["https://evil.test/back"])),
            ("redirect_uris", Value::Null),
            ("response_types", json!(["token"])),
            ("token_endpoint_auth_method", json!("client_secret_basic")),
            ("client_secret_expires_at", json!(5)),
        ] {
            assert!(with(name, value).is_err(), "{name}");
        }
        assert!(registered_in(&good, &asked, "client_secret_post").is_err());
    }

    #[test]
    fn what_was_given_is_told_apart_from_what_was_asked_for() {
        let asked = ["read".to_owned()];
        let said = granted(Some("read write"), &asked);
        assert_eq!(said["scopeSource"], "provider");
        assert_eq!(said["unrequestedScopes"], json!(["write"]));
        let silent = granted(None, &asked);
        assert_eq!(silent["scopeSource"], "requested_fallback");
        assert_eq!(silent["scopes"], json!(["read"]));
        // What a server says goes no further than a word of the standard.
        assert_eq!(known_error(&json!("paste your key here")), None);
        assert_eq!(told_of(None, "No"), "No");
        let lasts = |value: Value| tokens_in(&json!({ "expires_in": value }), String::new()).lasts;
        assert_eq!(lasts(json!("3600")), Some(3600));
        assert_eq!(lasts(json!(3600)), Some(3600));
        assert_eq!(lasts(json!(-1)), None);
        assert_eq!(lasts(json!("soon")), None);
    }
}
