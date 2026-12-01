//! Public, read-only links to one pane's text.
//!
//! A link is a capability: 24 random bytes that nobody can enumerate. It grants
//! reading that pane's text and nothing else: no input, no other pane, no
//! session. The computer that owns the pane keeps the list and answers every
//! request; a relay only forwards requests and renders the reply, and stores
//! nothing. A snapshot keeps the text taken when it was created, a live link
//! reads the pane each time it is asked.
//!
//! The page is served from the application's own origin, so its content is
//! untrusted input there: text is escaped, scripts and styles are fixed and
//! hash-pinned, and the document is sandboxed into an opaque origin.
use crate::{
    Shared,
    auth::{ApiError, error},
    core::Core,
};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

pub const MAX_SHARES: usize = 32;
/// Bounds one reply on the relay socket as well as the state file.
pub const MAX_TEXT: usize = 256 * 1024;
const MAX_TITLE: usize = 120;
const MAX_FILE: usize = 16 << 20;
/// Scrollback above the screen; Core keeps less for finished terminals.
const HISTORY: usize = 2000;
const TOKEN_BYTES: usize = 24;
const TOKEN_LEN: usize = 32;
/// Several viewers of one live link share a read.
const FRESH: Duration = Duration::from_millis(900);
/// Reconstructing alternate-screen history briefly scrolls the owner's pane.
/// Keep that capture while following the screen; only try to rebuild it this often.
const SCREEN_ONLY: Duration = Duration::from_secs(300);

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    token: String,
    terminal: String,
    title: String,
    live: bool,
    created: u64,
    /// A snapshot's text. A live link keeps nothing on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default)]
    updated: u64,
    #[serde(skip)]
    seen: Option<Seen>,
    #[serde(skip)]
    screen_only: Option<Instant>,
    #[serde(skip)]
    refreshing: std::sync::Arc<tokio::sync::Mutex<()>>,
}
#[derive(Clone)]
struct Seen {
    at: Instant,
    text: String,
    /// A captured transcript ends with the original screen. Keep it intact:
    /// without a reliable overlap after redraw/reflow, trimming can lose history.
    stitched: Option<std::sync::Arc<str>>,
    updated: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    History,
    Stitched,
    Screen,
}

impl Seen {
    fn refresh(previous: Option<&Self>, text: String, kind: ReadKind) -> Self {
        let stitched = match kind {
            ReadKind::History => None,
            ReadKind::Stitched => Some(std::sync::Arc::<str>::from(text.as_str())),
            ReadKind::Screen => previous.and_then(|seen| seen.stitched.clone()),
        };
        let text = match (&stitched, kind) {
            (Some(capture), ReadKind::Screen) if capture.as_ref() == text || text.is_empty() => {
                capture.to_string()
            }
            (Some(capture), ReadKind::Screen)
                if capture
                    .strip_suffix(text.as_str())
                    .is_some_and(|head| head.ends_with('\n')) =>
            {
                capture.to_string()
            }
            (Some(capture), ReadKind::Screen) => {
                bound(&format!("{capture}\n\n── Current screen ──\n{text}"))
            }
            _ => text,
        };
        Self {
            at: Instant::now(),
            updated: previous
                .filter(|seen| seen.text == text)
                .map_or_else(now, |seen| seen.updated),
            text,
            stitched,
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    schema_version: u32,
    shares: Vec<Entry>,
}

pub struct Shares {
    path: PathBuf,
    /// Link path below the application root: `share/` or `share/<machine>/`.
    prefix: String,
    entries: Mutex<Vec<Entry>>,
    /// Why links cannot be opened right now, if they cannot.
    unsupported: Mutex<Option<&'static str>>,
}

/// What a link shows now.
pub struct Page {
    pub title: String,
    pub live: bool,
    pub text: String,
    pub rev: String,
    pub created: u64,
    pub updated: u64,
    /// A live link whose pane cannot be read any more; `text` is the last seen.
    pub ended: bool,
}
pub enum Public {
    Missing,
    Unchanged,
    Page(Page),
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
pub fn valid_token(token: &str) -> bool {
    token.len() == TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
pub fn valid_rev(rev: &str) -> bool {
    !rev.is_empty() && rev.len() <= 64 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}
fn valid_terminal(terminal: &str) -> bool {
    !terminal.is_empty() && terminal.len() <= 512 && !terminal.chars().any(char::is_control)
}
fn clean_title(title: &str) -> String {
    let title: String = title
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE)
        .collect();
    let title = title.trim();
    if title.is_empty() {
        "Shared pane".into()
    } else {
        title.into()
    }
}
/// Keep the end: that is where a terminal's news is.
fn bound(text: &str) -> String {
    let text = text.trim_end_matches(['\n', '\r', ' ']);
    if text.len() <= MAX_TEXT {
        return text.into();
    }
    let mut start = text.len() - MAX_TEXT;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    tail.split_once('\n').map_or(tail, |(_, rest)| rest).into()
}
fn rev(page: &Page) -> String {
    let mut hash = Sha256::new();
    hash.update([page.live as u8, page.ended as u8]);
    hash.update(page.title.as_bytes());
    hash.update([0]);
    hash.update(page.text.as_bytes());
    hash.finalize()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Shares {
    pub fn open(path: PathBuf, prefix: String, reset: bool) -> Result<std::sync::Arc<Self>> {
        if reset && path.try_exists()? {
            std::fs::remove_file(&path)?;
        }
        let entries = if path.try_exists()? {
            let file: File =
                serde_json::from_slice(&crate::relay_crypto::read_private(&path, MAX_FILE)?)?;
            ensure!(file.schema_version == 1, "Unsupported shared links file");
            let mut entries = file.shares;
            entries.retain(|e| {
                valid_token(&e.token)
                    && valid_terminal(&e.terminal)
                    && e.text.as_ref().is_none_or(|t| t.len() <= MAX_TEXT)
            });
            entries.truncate(MAX_SHARES);
            entries
        } else {
            Vec::new()
        };
        Ok(std::sync::Arc::new(Self {
            path,
            prefix,
            entries: Mutex::new(entries),
            unsupported: Mutex::new(None),
        }))
    }
    /// `Some(reason)`: links exist but nobody can open them now.
    pub fn set_unsupported(&self, reason: Option<&'static str>) {
        *self.unsupported.lock().unwrap() = reason;
    }
    fn save(&self, entries: &[Entry]) -> Result<()> {
        crate::relay_crypto::write_private(
            &self.path,
            &serde_json::to_vec(&File {
                schema_version: 1,
                shares: entries.to_vec(),
            })?,
        )
    }
    fn describe(&self, entry: &Entry) -> Value {
        json!({"id":entry.id,"path":format!("{}{}", self.prefix, entry.token),"terminal":entry.terminal,
            "title":entry.title,"live":entry.live,"created":entry.created})
    }
    pub fn list(&self) -> Value {
        let unsupported = *self.unsupported.lock().unwrap();
        let entries = self.entries.lock().unwrap();
        json!({"supported":unsupported.is_none(),"reason":unsupported,"limit":MAX_SHARES,
            "shares":entries.iter().map(|e| self.describe(e)).collect::<Vec<_>>()})
    }
    async fn read(core: &Core, terminal: &str, lines: usize) -> Result<(String, ReadKind)> {
        let result = core
            .call("terminal.read", json!({"terminal":terminal,"lines":lines}))
            .await?;
        let text = result["text"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("unreadable pane"))?;
        let kind = match result["how"].as_str() {
            Some("history") => ReadKind::History,
            Some("stitched") => ReadKind::Stitched,
            _ => ReadKind::Screen,
        };
        Ok((bound(text), kind))
    }
    pub async fn create(
        &self,
        core: &Core,
        terminal: &str,
        title: &str,
        live: bool,
    ) -> Result<Value, ApiError> {
        if !valid_terminal(terminal) {
            return Err(error(StatusCode::BAD_REQUEST, "Invalid pane"));
        }
        if let Some(reason) = *self.unsupported.lock().unwrap() {
            return Err(error(StatusCode::CONFLICT, reason));
        }
        if self.entries.lock().unwrap().len() >= MAX_SHARES {
            return Err(error(
                StatusCode::CONFLICT,
                "Too many shared links. Stop sharing one and try again.",
            ));
        }
        // Core errors may contain paths or terminal text. Never reflect them.
        let (text, kind) = Self::read(core, terminal, HISTORY).await.map_err(|_| {
            error(
                StatusCode::BAD_GATEWAY,
                "This pane could not be read. Check that it is still open and try again.",
            )
        })?;
        let created = now();
        let entry = Entry {
            id: crate::relay_crypto::random_token(9),
            token: crate::relay_crypto::random_token(TOKEN_BYTES),
            terminal: terminal.into(),
            title: clean_title(title),
            live,
            created,
            updated: created,
            text: (!live).then(|| text.clone()),
            seen: live.then(|| Seen::refresh(None, text, kind)),
            screen_only: (live && kind != ReadKind::History).then(|| Instant::now() + SCREEN_ONLY),
            refreshing: Default::default(),
        };
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= MAX_SHARES {
            return Err(error(StatusCode::CONFLICT, "Too many shared links."));
        }
        entries.push(entry);
        if self.save(&entries).is_err() {
            entries.pop();
            return Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The link could not be saved, so it was not created.",
            ));
        }
        Ok(json!({"share":self.describe(entries.last().expect("pushed"))}))
    }
    /// `None` stops every link.
    pub fn revoke(&self, id: Option<&str>) -> Result<usize, ApiError> {
        let mut entries = self.entries.lock().unwrap();
        let kept: Vec<Entry> = entries
            .iter()
            .filter(|e| id.is_some_and(|id| e.id != id))
            .cloned()
            .collect();
        let removed = entries.len() - kept.len();
        if removed > 0 {
            // A link that is still on disk would come back after a restart.
            self.save(&kept).map_err(|_| {
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The change could not be saved; the link still works.",
                )
            })?;
            *entries = kept;
        }
        Ok(removed)
    }
    /// The only unauthenticated entry point. `since` is the reader's revision.
    pub async fn public(&self, core: &Core, token: &str, since: Option<&str>) -> Public {
        if !valid_token(token) {
            return Public::Missing;
        }
        let found = {
            let entries = self.entries.lock().unwrap();
            // Compare every entry: timing must not depend on which one matched.
            let mut found = None;
            for entry in entries.iter() {
                if bool::from(entry.token.as_bytes().ct_eq(token.as_bytes())) {
                    found = Some(entry.clone());
                }
            }
            found
        };
        let Some(mut entry) = found else {
            return Public::Missing;
        };
        // Coalesce readers so simultaneous polls cannot queue more scroll probes
        // or replace a freshly stitched transcript with an older screen read.
        let refreshing = entry.refreshing.clone();
        let _refresh = if entry.text.is_none() {
            let guard = refreshing.lock().await;
            let entries = self.entries.lock().unwrap();
            let Some(current) = entries.iter().find(|e| e.id == entry.id) else {
                return Public::Missing;
            };
            entry = current.clone();
            Some(guard)
        } else {
            None
        };
        let mut page = Page {
            title: entry.title.clone(),
            live: entry.live,
            text: String::new(),
            rev: String::new(),
            created: entry.created,
            updated: entry.updated,
            ended: false,
        };
        if let Some(text) = &entry.text {
            page.text.clone_from(text);
        } else if let Some(seen) = entry.seen.as_ref().filter(|s| s.at.elapsed() < FRESH) {
            page.text.clone_from(&seen.text);
            page.updated = seen.updated;
        } else {
            let screen_only = entry
                .screen_only
                .is_some_and(|until| until > Instant::now());
            let read =
                Self::read(core, &entry.terminal, if screen_only { 0 } else { HISTORY }).await;
            let mut entries = self.entries.lock().unwrap();
            let Some(current) = entries.iter_mut().find(|e| e.id == entry.id) else {
                return Public::Missing;
            };
            match read {
                Ok((text, kind)) => {
                    let seen = Seen::refresh(entry.seen.as_ref(), text, kind);
                    page.updated = seen.updated;
                    page.text.clone_from(&seen.text);
                    current.seen = Some(seen);
                    if !screen_only {
                        current.screen_only =
                            (kind != ReadKind::History).then(|| Instant::now() + SCREEN_ONLY);
                    }
                }
                Err(_) => {
                    // The pane was closed, or Core is away: keep what was last shown.
                    if let Some(seen) = &entry.seen {
                        page.text.clone_from(&seen.text);
                        page.updated = seen.updated;
                    }
                    page.ended = true;
                }
            }
        }
        page.rev = rev(&page);
        if since == Some(page.rev.as_str()) {
            return Public::Unchanged;
        }
        Public::Page(page)
    }
}

impl Page {
    pub fn to_json(&self) -> Value {
        json!({"v":1,"title":self.title,"live":self.live,"text":self.text,"rev":self.rev,
            "createdAt":self.created,"updatedAt":self.updated,"ended":self.ended})
    }
    /// A relayed reply is as untrusted as any other public input.
    pub fn from_json(value: &Value) -> Option<Self> {
        let text = value["text"].as_str()?;
        let rev = value["rev"].as_str()?;
        if value["v"] != 1 || text.len() > MAX_TEXT || !valid_rev(rev) {
            return None;
        }
        Some(Self {
            title: clean_title(value["title"].as_str()?),
            live: value["live"].as_bool()?,
            text: text.into(),
            rev: rev.into(),
            created: value["createdAt"].as_u64()?,
            updated: value["updatedAt"].as_u64()?,
            ended: value["ended"].as_bool()?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Format {
    Html,
    Text,
    Json,
}
/// `?format=text|json|html` wins; otherwise a client that asks for JSON or plain
/// text and not HTML gets that. `since` is the revision the reader already has.
pub fn negotiate(query: Option<&str>, headers: &HeaderMap) -> (Format, Option<String>) {
    let mut format = None;
    let mut since = None;
    for pair in query.unwrap_or("").split('&') {
        match pair.split_once('=') {
            Some(("format", "text" | "txt")) => format = Some(Format::Text),
            Some(("format", "json")) => format = Some(Format::Json),
            Some(("format", "html")) => format = Some(Format::Html),
            Some(("since", value)) if valid_rev(value) => since = Some(value.to_owned()),
            _ => {}
        }
    }
    let format = format.unwrap_or_else(|| {
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if accept.contains("text/html") {
            Format::Html
        } else if accept.contains("application/json") {
            Format::Json
        } else if accept.contains("text/plain") {
            Format::Text
        } else {
            Format::Html
        }
    });
    (format, since)
}

const STYLE: &str = include_str!("share.css");
const SCRIPT: &str = include_str!("share.js");
fn policy() -> &'static str {
    static POLICY: OnceLock<String> = OnceLock::new();
    POLICY.get_or_init(|| {
        let pin = |source: &str| STANDARD.encode(Sha256::digest(source.as_bytes()));
        // `sandbox` without allow-same-origin: this document cannot reach the
        // application's storage, cookies or keys even if escaping ever failed.
        format!(
            "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; connect-src 'self'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'; sandbox allow-scripts",
            pin(SCRIPT),
            pin(STYLE)
        )
    })
}
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Not valid in HTML text; a terminal read should not contain them.
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}
fn finish(status: StatusCode, content_type: &'static str, body: String) -> Response {
    let mut response = (status, body).into_response();
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(policy()).expect("policy is ASCII"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
    // The sandboxed page has an opaque origin, and the link is the only secret:
    // no cookie or other ambient credential changes what this returns.
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}
fn document(title: &str, attributes: &str, kind: &str, status: &str, text: &str) -> String {
    // The parser drops one newline after <pre>; add it so the text is exact.
    format!(
        "<!doctype html>\n<html lang=\"en\"{attributes}>\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex, nofollow, noarchive\">\n\
         <meta name=\"description\" content=\"Read-only text of a terminal pane shared from Herdr.\">\n\
         <title>{title} · Herdr</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<header>\n\
         <h1>{title}</h1>\n<span id=\"kind\">{kind}</span>\n<span id=\"status\">{status}</span>\n\
         <span class=\"grow\"></span>\n<button id=\"wrap\" type=\"button\" aria-pressed=\"false\">Wrap</button>\n\
         <a href=\"?format=text\">Plain text</a>\n</header>\n\
         <pre id=\"text\" tabindex=\"0\" aria-label=\"Pane text, read-only\">\n{text}</pre>\n\
         <script>{SCRIPT}</script>\n</body>\n</html>\n",
        title = escape(title),
        text = escape(text),
    )
}
pub fn render(page: &Page, format: Format) -> Response {
    match format {
        Format::Json => finish(
            StatusCode::OK,
            "application/json",
            page.to_json().to_string(),
        ),
        Format::Text => finish(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            format!("{}\n", page.text),
        ),
        Format::Html => {
            let attributes = format!(
                " data-live=\"{}\" data-ended=\"{}\" data-rev=\"{}\" data-updated=\"{}\"",
                page.live as u8, page.ended as u8, page.rev, page.updated
            );
            let (kind, status) = match (page.live, page.ended) {
                (false, _) => ("Snapshot", "Does not update"),
                (true, false) => ("Live", "Follows the pane"),
                (true, true) => ("Ended", "The pane is no longer available"),
            };
            finish(
                StatusCode::OK,
                "text/html; charset=utf-8",
                document(&page.title, &attributes, kind, status, &page.text),
            )
        }
    }
}
pub fn unchanged() -> Response {
    finish(
        StatusCode::OK,
        "application/json",
        json!({"v":1,"unchanged":true}).to_string(),
    )
}
/// `404`: no such link (any more). `503`: its computer cannot answer now.
pub fn unavailable(status: StatusCode, format: Format) -> Response {
    let (title, message) = if status == StatusCode::NOT_FOUND {
        (
            "Link not available",
            "This shared pane does not exist or is no longer shared. Ask for a new link.",
        )
    } else if status == StatusCode::TOO_MANY_REQUESTS {
        (
            "Too many requests",
            "This link is being opened too often. Wait a moment and try again.",
        )
    } else {
        (
            "Computer not reachable",
            "The computer sharing this pane is not connected right now. Try again later.",
        )
    };
    match format {
        Format::Json => finish(
            status,
            "application/json",
            json!({"error":{"message":message}}).to_string(),
        ),
        Format::Text => finish(status, "text/plain; charset=utf-8", format!("{message}\n")),
        Format::Html => finish(
            status,
            "text/html; charset=utf-8",
            document(title, " data-error=\"1\"", "Unavailable", "", message),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    terminal: String,
    #[serde(default)]
    title: String,
    live: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    /// Absent: stop every link of this computer.
    #[serde(default)]
    id: Option<String>,
}
fn store(app: &Shared) -> Result<&std::sync::Arc<Shares>, ApiError> {
    app.core
        .shares
        .get()
        .ok_or_else(|| error(StatusCode::NOT_IMPLEMENTED, "Sharing is not available here"))
}
async fn list(State(app): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    Ok(Json(store(&app)?.list()))
}
async fn create(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Create>,
) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    app.auth.same_origin(&headers, false)?;
    let shares = store(&app)?;
    Ok(Json(
        shares
            .create(&app.core, &body.terminal, &body.title, body.live)
            .await?,
    ))
}
async fn revoke(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Revoke>,
) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    app.auth.same_origin(&headers, false)?;
    let removed = store(&app)?.revoke(body.id.as_deref())?;
    Ok(Json(json!({"revoked":removed})))
}
/// Local server: the link is served by this process, to anyone who can reach it.
async fn open(
    State(app): State<Shared>,
    Path(token): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let (format, since) = negotiate(query.as_deref(), &headers);
    let Some(shares) = app.core.shares.get() else {
        return unavailable(StatusCode::NOT_FOUND, format);
    };
    match shares.public(&app.core, &token, since.as_deref()).await {
        Public::Missing => unavailable(StatusCode::NOT_FOUND, format),
        Public::Unchanged => unchanged(),
        Public::Page(page) => render(&page, format),
    }
}
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/shares", get(list).post(create))
        .route("/api/shares/revoke", post(revoke))
        .route("/share/{token}", get(open))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn store(dir: &std::path::Path) -> std::sync::Arc<Shares> {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Shares::open(dir.join("shares.json"), "share/".into(), false).unwrap()
    }
    fn snapshot(shares: &Shares, text: &str) -> String {
        let token = crate::relay_crypto::random_token(TOKEN_BYTES);
        let mut entries = shares.entries.lock().unwrap();
        entries.push(Entry {
            id: crate::relay_crypto::random_token(9),
            token: token.clone(),
            terminal: "t1".into(),
            title: "build".into(),
            live: false,
            created: 7,
            updated: 7,
            text: Some(text.into()),
            seen: None,
            screen_only: None,
            refreshing: Default::default(),
        });
        shares.save(&entries).unwrap();
        token
    }

    #[tokio::test]
    async fn live_history_survives_screen_reads_and_failed_reconstruction() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let core = Core::new(path);
        let shares = store(dir.path());
        let server = tokio::spawn(async move {
            let (io, _) = listener.accept().await.unwrap();
            let mut io = BufReader::new(io);
            for (method, lines, result) in [
                ("hello", 0, json!({"generation":1})),
                (
                    "terminal.read",
                    HISTORY,
                    json!({"how":"stitched","text":"old message\noriginal screen"}),
                ),
                (
                    "terminal.read",
                    0,
                    json!({"how":"screen","text":"original screen"}),
                ),
                (
                    "terminal.read",
                    0,
                    json!({"how":"screen","text":"redrawn screen"}),
                ),
                (
                    "terminal.read",
                    HISTORY,
                    json!({"how":"screen","text":"busy screen","why":"working"}),
                ),
                (
                    "terminal.read",
                    HISTORY,
                    json!({"how":"stitched","text":"old message\nnew message\ncurrent screen"}),
                ),
                (
                    "terminal.read",
                    HISTORY,
                    json!({"how":"history","text":"shell history\nshell prompt"}),
                ),
            ] {
                let mut line = String::new();
                io.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], method);
                if method == "terminal.read" {
                    assert_eq!(request["params"]["lines"], lines);
                }
                let response = json!({"id":request["id"],"result":result});
                io.get_mut()
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let share = shares.create(&core, "t1", "agent", true).await.unwrap();
        let token = share["share"]["path"]
            .as_str()
            .unwrap()
            .strip_prefix("share/")
            .unwrap();
        for (retry_history, expected) in [
            (false, "old message\noriginal screen"),
            (
                false,
                "old message\noriginal screen\n\n── Current screen ──\nredrawn screen",
            ),
            (
                true,
                "old message\noriginal screen\n\n── Current screen ──\nbusy screen",
            ),
            (true, "old message\nnew message\ncurrent screen"),
            (true, "shell history\nshell prompt"),
        ] {
            {
                let mut entries = shares.entries.lock().unwrap();
                let entry = &mut entries[0];
                entry.seen.as_mut().unwrap().at = Instant::now() - FRESH;
                if retry_history {
                    entry.screen_only = Some(Instant::now());
                }
            }
            let Public::Page(page) = shares.public(&core, token, None).await else {
                panic!("expected a page");
            };
            assert_eq!(page.text, expected);
            assert!(matches!(
                shares.public(&core, token, Some(&page.rev)).await,
                Public::Unchanged
            ));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_survives_restart_and_stops_when_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new("/nonexistent".into());
        let shares = store(dir.path());
        let token = snapshot(&shares, "hello");
        assert_eq!(token.len(), TOKEN_LEN);
        let mode = std::fs::metadata(dir.path().join("shares.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(shares);
        let shares = store(dir.path());
        let Public::Page(page) = shares.public(&core, &token, None).await else {
            panic!("snapshot lost")
        };
        assert_eq!(
            (page.text.as_str(), page.live, page.ended),
            ("hello", false, false)
        );
        assert!(matches!(
            shares.public(&core, &token, Some(&page.rev)).await,
            Public::Unchanged
        ));
        // Another link's token, a truncated one and a wrong one all look the same.
        let mut wrong = token.clone();
        wrong.replace_range(..1, if token.starts_with('A') { "B" } else { "A" });
        for token in [wrong.as_str(), &token[..31], "", "../shares.json"] {
            assert!(matches!(
                shares.public(&core, token, None).await,
                Public::Missing
            ));
        }
        let listed = shares.list();
        assert_eq!(listed["shares"][0]["path"], format!("share/{token}"));
        let id = listed["shares"][0]["id"].as_str().unwrap().to_owned();
        assert_eq!(shares.revoke(Some("unknown")).unwrap(), 0);
        assert_eq!(shares.revoke(Some(&id)).unwrap(), 1);
        assert!(matches!(
            shares.public(&core, &token, None).await,
            Public::Missing
        ));
        assert!(matches!(
            store(dir.path()).public(&core, &token, None).await,
            Public::Missing
        ));
    }

    #[tokio::test]
    async fn unreadable_pane_refuses_a_link_and_ends_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new("/nonexistent".into());
        let shares = store(dir.path());
        assert!(shares.create(&core, "t1", "x", true).await.is_err());
        assert!(shares.create(&core, "bad\nname", "x", false).await.is_err());
        assert_eq!(shares.list()["shares"], json!([]));
        let token = snapshot(&shares, "");
        {
            let mut entries = shares.entries.lock().unwrap();
            entries[0].live = true;
            entries[0].text = None;
            entries[0].seen = Some(Seen {
                at: Instant::now() - Duration::from_secs(5),
                text: "last words".into(),
                stitched: None,
                updated: 9,
            });
        }
        let Public::Page(page) = shares.public(&core, &token, None).await else {
            panic!("live link lost")
        };
        assert!(page.live && page.ended);
        assert_eq!((page.text.as_str(), page.updated), ("last words", 9));
        shares.set_unsupported(Some("Not now"));
        assert_eq!(shares.list()["supported"], false);
        assert_eq!(shares.revoke(None).unwrap(), 1);
    }

    #[test]
    fn page_is_escaped_sandboxed_and_never_cached() {
        let page = Page {
            title: "</title><script>alert(1)</script>".into(),
            live: true,
            text: "a <b> & \"c\" </pre><img src=x onerror=alert(1)>\u{1b}[31m".into(),
            rev: "abc123".into(),
            created: 1,
            updated: 2,
            ended: false,
        };
        let response = render(&page, Format::Html);
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(csp.starts_with("default-src 'none'; script-src 'sha256-"));
        assert!(csp.ends_with("sandbox allow-scripts"));
        assert!(!csp.contains("unsafe") && !csp.contains("allow-same-origin"));
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert!(
            response.headers()["x-robots-tag"]
                .to_str()
                .unwrap()
                .contains("noindex")
        );
        let body = document(&page.title, "", "Live", "", &page.text);
        assert_eq!(body.matches("<script>").count(), 1);
        assert_eq!(body.matches("</pre>").count(), 1);
        assert!(!body.contains("<img") && !body.contains('\u{1b}'));
        assert!(body.contains("a &lt;b&gt; &amp; &quot;c&quot; &lt;/pre&gt;"));
        // The fixed sources cannot close their own element.
        assert!(!SCRIPT.contains("</script") && !STYLE.contains("</style"));
        let parsed = Page::from_json(&page.to_json()).unwrap();
        assert_eq!(parsed.text, page.text);
        assert!(Page::from_json(&json!({"v":1,"title":"t","live":true,"text":"x","rev":"<x>","createdAt":1,"updatedAt":1,"ended":false})).is_none());
    }

    #[test]
    fn formats_bounds_and_titles() {
        let mut headers = HeaderMap::new();
        assert_eq!(negotiate(None, &headers).0, Format::Html);
        assert_eq!(negotiate(Some("format=text"), &headers).0, Format::Text);
        assert_eq!(
            negotiate(Some("format=json&since=ab12"), &headers),
            (Format::Json, Some("ab12".into()))
        );
        assert_eq!(negotiate(Some("since=<x>"), &headers).1, None);
        headers.insert(header::ACCEPT, "text/plain".parse().unwrap());
        assert_eq!(negotiate(None, &headers).0, Format::Text);
        headers.insert(header::ACCEPT, "text/html,*/*".parse().unwrap());
        assert_eq!(negotiate(None, &headers).0, Format::Html);
        assert_eq!(clean_title(" \u{7}\n "), "Shared pane");
        assert_eq!(clean_title(&"x".repeat(500)).len(), MAX_TITLE);
        let long = format!("first\n{}last", "éé\n".repeat(MAX_TEXT / 4));
        let kept = bound(&long);
        assert!(kept.len() <= MAX_TEXT && kept.ends_with("\nlast") && !kept.contains("first"));
        assert_eq!(bound("a\n\n  \n"), "a");
        assert_eq!(
            unavailable(StatusCode::NOT_FOUND, Format::Text).status(),
            StatusCode::NOT_FOUND
        );
    }
}
