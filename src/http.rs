//! Optional HTTP API with a generated OpenAPI description.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path as FilePath;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use log::{error, info};
use serde::{Deserialize, Serialize};
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
use utoipa::{IntoParams, Modify, OpenApi, ToSchema};
use utoipa_swagger_ui::SwaggerUi;

use crate::mcp::{parse_time, resolve};
use crate::qr;
use crate::settings::{self, Change, Settings};
use crate::store::{self, MessageFilter};
use crate::wa::{Link, WhatsApp};

type App = State<Arc<WhatsApp>>;
type Reply<T> = std::result::Result<Json<T>, Failure>;

#[derive(OpenApi)]
#[openapi(
    info(title = "whatsapp-mcp-rust"),
    paths(
        status, link, link_png, chats, messages, send, feed, react, media, get_settings,
        change_settings
    ),
    modifiers(&Token),
    security(("token" = []))
)]
struct Api;

struct Token;

impl Modify for Token {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        let scheme = SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer));
        api.components
            .get_or_insert_with(Default::default)
            .add_security_scheme("token", scheme);
    }
}

/// Starts listening; the server then runs in the background.
pub async fn start(app: Arc<WhatsApp>, address: &str, dir: &FilePath) -> Result<()> {
    let token = token(&dir.join("api-token"))?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot open the HTTP API on {address}"))?;
    info!(
        "HTTP API on http://{address}, documentation on /docs, token in {}",
        dir.join("api-token").display()
    );
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router(app, token)).await {
            error!("The HTTP API stopped: {e}");
        }
    });
    Ok(())
}

/// Reads the access token, or creates one that only the owner can read.
fn token(path: &FilePath) -> Result<String> {
    if let Ok(found) = std::fs::read_to_string(path) {
        let found = found.trim();
        if found.len() >= 32 {
            return Ok(found.to_string());
        }
    }
    let mut random = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(token.as_bytes())?;
    Ok(token)
}

fn router(app: Arc<WhatsApp>, token: String) -> Router {
    let token: Arc<str> = token.into();
    Router::new()
        .route("/status", get(status))
        .route("/link", post(link))
        .route("/link.png", get(link_png))
        .route("/chats", get(chats))
        .route("/messages", get(messages).post(send))
        .route("/messages/{n}/reaction", put(react))
        .route("/messages/{n}/media", get(media))
        .route("/feed", get(feed))
        .route("/settings", get(get_settings).patch(change_settings))
        .route_layer(middleware::from_fn(move |request: Request, next: Next| {
            let token = token.clone();
            async move {
                let given = request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
                    .unwrap_or_default();
                if same(given.as_bytes(), token.as_bytes()) {
                    next.run(request).await
                } else {
                    Failure(StatusCode::UNAUTHORIZED, "Missing or wrong token".into())
                        .into_response()
                }
            }
        }))
        .with_state(app)
        .merge(SwaggerUi::new("/docs").url("/openapi.json", Api::openapi()))
}

/// Compares without revealing through timing how much was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

struct Failure(StatusCode, String);

#[derive(Serialize, ToSchema)]
struct Problem {
    error: String,
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(Problem { error: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        let internal = e
            .chain()
            .any(|c| c.is::<rusqlite::Error>() || c.is::<std::io::Error>());
        let code = if internal {
            error!("Request failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        Self(code, format!("{e:#}"))
    }
}

fn connected(app: &WhatsApp) -> std::result::Result<(), Failure> {
    if app.status().state == Link::Connected {
        return Ok(());
    }
    let hint = "WhatsApp is not connected; see /status and /link";
    Err(Failure(StatusCode::SERVICE_UNAVAILABLE, hint.into()))
}

fn upstream(e: anyhow::Error) -> Failure {
    Failure(StatusCode::BAD_GATEWAY, format!("{e:#}"))
}

fn existing(app: &WhatsApp, n: i64) -> std::result::Result<store::Message, Failure> {
    let missing = |e: anyhow::Error| Failure(StatusCode::NOT_FOUND, e.to_string());
    app.store.get(n).map_err(missing)
}

#[derive(Serialize, ToSchema)]
struct Reaction {
    emoji: String,
    from: String,
}

#[derive(Serialize, ToSchema)]
struct Message {
    /// Number of the message, used to reply, react or get its media.
    n: i64,
    /// Position in the feed. Goes up whenever the message changes.
    seq: i64,
    /// Address of the group or person.
    chat: String,
    chat_name: String,
    /// Address of the sender.
    sender: Option<String>,
    sender_name: String,
    from_me: bool,
    #[schema(format = DateTime)]
    time: String,
    /// `text`, `image`, `video`, `audio`, `document` and so on.
    kind: String,
    text: Option<String>,
    /// Number of the message this one replies to.
    reply_to: Option<i64>,
    edited: bool,
    deleted: bool,
    reactions: Vec<Reaction>,
    /// Whether the attachment is already stored here.
    media_stored: bool,
}

impl From<store::Message> for Message {
    fn from(m: store::Message) -> Self {
        Self {
            n: m.n,
            seq: m.seq,
            chat: m.chat_jid,
            chat_name: m.chat_name,
            sender: m.sender_jid,
            sender_name: m.sender_name,
            from_me: m.from_me,
            time: jiff::Timestamp::from_second(m.timestamp)
                .unwrap_or_default()
                .to_string(),
            kind: m.kind,
            text: m.text,
            reply_to: m.reply_to,
            edited: m.edited,
            deleted: m.deleted,
            reactions: m
                .reactions
                .into_iter()
                .map(|(emoji, from)| Reaction { emoji, from })
                .collect(),
            media_stored: m.media.is_some(),
        }
    }
}

fn list(found: Vec<store::Message>) -> Vec<Message> {
    found.into_iter().map(Message::from).collect()
}

#[derive(Serialize, ToSchema)]
struct Status {
    state: Link,
    account: Option<String>,
    history_sync_percent: Option<u32>,
    stored_chats: i64,
    stored_messages: i64,
    version: &'static str,
}

/// Connection state and archive size
#[utoipa::path(get, path = "/status", responses((status = 200, body = Status)))]
async fn status(State(app): App) -> Reply<Status> {
    let (stored_chats, stored_messages) = app.store.counts()?;
    let s = app.status();
    Ok(Json(Status {
        state: s.state,
        account: s.account,
        history_sync_percent: s.history_sync_percent,
        stored_chats,
        stored_messages,
        version: env!("CARGO_PKG_VERSION"),
    }))
}

#[derive(Serialize, ToSchema)]
struct Pairing {
    /// True when no scan is needed.
    linked: bool,
    account: Option<String>,
    /// Content of the QR code, to draw it yourself.
    qr: Option<String>,
    /// The QR code as a `data:image/png` URL.
    qr_png: Option<String>,
}

/// Get a QR code to link a phone
///
/// Waits up to 20 seconds. A code expires within a minute; ask again for the
/// next one until `linked` is true.
#[utoipa::path(post, path = "/link", responses(
    (status = 200, body = Pairing), (status = 502, body = Problem)))]
async fn link(State(app): App) -> Reply<Pairing> {
    let s = app.link().await.map_err(upstream)?;
    let png = s.qr.as_deref().map(qr::png).transpose()?;
    Ok(Json(Pairing {
        linked: s.state == Link::Connected,
        account: s.account,
        qr: s.qr,
        qr_png: png.map(|p| {
            let data = base64::engine::general_purpose::STANDARD.encode(p);
            format!("data:image/png;base64,{data}")
        }),
    }))
}

/// The same QR code as an image; 409 when already linked
#[utoipa::path(get, path = "/link.png", responses(
    (status = 200, content_type = "image/png", body = [u8]),
    (status = 409, body = Problem), (status = 502, body = Problem)))]
async fn link_png(State(app): App) -> std::result::Result<Response, Failure> {
    let Some(code) = app.link().await.map_err(upstream)?.qr else {
        return Err(Failure(StatusCode::CONFLICT, "Already linked".into()));
    };
    let headers = [
        (header::CONTENT_TYPE, "image/png"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    Ok((headers, qr::png(&code)?).into_response())
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
struct ChatsQuery {
    /// Part of a name or number.
    query: Option<String>,
    /// Only messages that still need your answer.
    #[serde(default)]
    waiting: bool,
    /// Default 20, at most 200.
    limit: Option<u32>,
}

/// Chats, each with its last message, newest first
#[utoipa::path(get, path = "/chats", params(ChatsQuery),
    responses((status = 200, body = Vec<Message>)))]
async fn chats(State(app): App, Query(q): Query<ChatsQuery>) -> Reply<Vec<Message>> {
    let me = app.status().account;
    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let found = if q.waiting {
        connected(&app)?;
        app.store.waiting(&me.unwrap_or_default(), limit)?
    } else {
        let query = q.query.as_deref().filter(|q| !q.is_empty());
        app.store.chats(me.as_deref(), query, limit)?
    };
    Ok(Json(list(found)))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
struct MessagesQuery {
    /// Name, phone number or address. Leave out for all chats.
    chat: Option<String>,
    /// Text to search for.
    query: Option<String>,
    /// Date or time, like `2026-01-31` or `2026-01-31T18:00`.
    after: Option<String>,
    before: Option<String>,
    /// Only messages older than this message number.
    before_n: Option<i64>,
    /// Default 30, at most 500.
    limit: Option<u32>,
}

/// Read a chat or search, oldest first
#[utoipa::path(get, path = "/messages", params(MessagesQuery), responses(
    (status = 200, body = Vec<Message>), (status = 400, body = Problem)))]
async fn messages(State(app): App, Query(q): Query<MessagesQuery>) -> Reply<Vec<Message>> {
    let time = |t: Option<String>| t.as_deref().map(parse_time).transpose();
    let filter = MessageFilter {
        chat_jid: q.chat.map(|c| resolve(&app.store, &c, false)).transpose()?,
        query: q.query.filter(|q| !q.is_empty()),
        after: time(q.after)?,
        before: time(q.before)?,
        before_n: q.before_n,
        limit: q.limit.unwrap_or(30).clamp(1, 500),
    };
    let me = app.status().account;
    Ok(Json(list(app.store.messages(me.as_deref(), &filter)?)))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
struct FeedQuery {
    /// The `next` value of the previous call; 0 starts at the beginning.
    #[serde(default)]
    after: i64,
    /// Seconds to wait for something new, at most 60.
    #[serde(default)]
    wait: u64,
    /// Default 100, at most 500.
    limit: Option<u32>,
}

#[derive(Serialize, ToSchema)]
struct Feed {
    messages: Vec<Message>,
    /// Save this after handling the messages, and pass it as `after`.
    next: i64,
}

/// Every message, for workers
///
/// Returns messages in the order they were stored. A message comes back when
/// it is edited, deleted, reacted to, or its media is stored, so handle `n`
/// as the key.
#[utoipa::path(get, path = "/feed", params(FeedQuery), responses((status = 200, body = Feed)))]
async fn feed(State(app): App, Query(q): Query<FeedQuery>) -> Reply<Feed> {
    let until = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(60));
    let mut changes = app.store.changes();
    loop {
        changes.borrow_and_update();
        let me = app.status().account;
        let limit = q.limit.unwrap_or(100).clamp(1, 500);
        let found = app.store.feed(me.as_deref(), q.after, limit)?;
        let waited = found.is_empty()
            && matches!(
                tokio::time::timeout_at(until, changes.changed()).await,
                Ok(Ok(()))
            );
        if !waited {
            return Ok(Json(Feed {
                next: found.last().map_or(q.after, |m| m.seq),
                messages: list(found),
            }));
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewText {
    /// Exact name of a contact or group, or a number with country code.
    #[schema(example = "+31612345678")]
    chat: String,
    text: String,
    /// Number of the message to quote.
    reply_to: Option<i64>,
}

/// Send a text
#[utoipa::path(post, path = "/messages", request_body = NewText, responses(
    (status = 200, body = Message), (status = 400, body = Problem),
    (status = 502, body = Problem), (status = 503, body = Problem)))]
async fn send(State(app): App, Json(m): Json<NewText>) -> Reply<Message> {
    let chat = resolve(&app.store, &m.chat, true)?;
    connected(&app)?;
    let n = app
        .send(&chat, &m.text, m.reply_to)
        .await
        .map_err(upstream)?;
    Ok(Json(app.store.get(n)?.into()))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct Emoji {
    /// Empty removes your reaction.
    #[schema(example = "👍")]
    emoji: String,
}

/// React to a message
#[utoipa::path(put, path = "/messages/{n}/reaction", params(("n" = i64, Path)),
    request_body = Emoji, responses(
    (status = 200, body = Message), (status = 404, body = Problem),
    (status = 502, body = Problem), (status = 503, body = Problem)))]
async fn react(State(app): App, Path(n): Path<i64>, Json(r): Json<Emoji>) -> Reply<Message> {
    existing(&app, n)?;
    connected(&app)?;
    app.react(n, &r.emoji).await.map_err(upstream)?;
    Ok(Json(app.store.get(n)?.into()))
}

/// Get the attachment of a message, downloading it if needed
#[utoipa::path(get, path = "/messages/{n}/media", params(("n" = i64, Path)), responses(
    (status = 200, content_type = "application/octet-stream", body = [u8]),
    (status = 404, body = Problem), (status = 502, body = Problem)))]
async fn media(State(app): App, Path(n): Path<i64>) -> std::result::Result<Response, Failure> {
    existing(&app, n)?;
    let (path, mime) = app.download(n).await.map_err(upstream)?;
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let safe = mime.bytes().all(|b| (b' '..=b'~').contains(&b));
    // The type comes from the sender, so browsers must save and not open it.
    let headers = [
        (
            header::CONTENT_TYPE,
            if safe {
                mime
            } else {
                "application/octet-stream".into()
            },
        ),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{file}\""),
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ];
    let bytes = tokio::fs::read(&path).await.map_err(anyhow::Error::from)?;
    Ok((headers, bytes).into_response())
}

/// What is stored, and for how long
#[utoipa::path(get, path = "/settings", responses((status = 200, body = Settings)))]
async fn get_settings(State(app): App) -> Reply<Settings> {
    Ok(Json(settings::get(&app)?))
}

/// Change what is stored
#[utoipa::path(patch, path = "/settings", request_body = Change, responses(
    (status = 200, body = Settings), (status = 400, body = Problem)))]
async fn change_settings(State(app): App, Json(c): Json<Change>) -> Reply<Settings> {
    Ok(Json(tokio::task::block_in_place(|| {
        settings::change(&app, c)
    })?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn everything_but_the_documentation_needs_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(store::Store::forever(&dir.path().join("t.db")));
        let secret = token(&dir.path().join("api-token")).unwrap();
        assert_eq!(token(&dir.path().join("api-token")).unwrap(), secret);
        let app = WhatsApp::new(store, dir.path(), "test".into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = router(app, secret.clone());
        tokio::spawn(async move { axum::serve(listener, service).await });

        let api = serde_json::to_value(Api::openapi()).unwrap();
        let mut routes: Vec<(String, String)> = Vec::new();
        for (path, methods) in api["paths"].as_object().unwrap() {
            for method in methods.as_object().unwrap().keys() {
                routes.push((method.to_uppercase(), path.replace("{n}", "1")));
            }
        }
        assert_eq!(routes.len(), 11);
        let ask = async |method: &str, path: &str, token: &str| {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Authorization: Bearer {token}\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            String::from_utf8_lossy(&reply[9..12]).to_string()
        };
        for (method, path) in &routes {
            assert_eq!(ask(method, path, "wrong").await, "401", "{method} {path}");
        }
        assert_eq!(ask("GET", "/status", &secret).await, "200");
        assert_eq!(ask("GET", "/messages/1/media", &secret).await, "404");
        assert_eq!(ask("GET", "/openapi.json", "").await, "200");
    }
}
