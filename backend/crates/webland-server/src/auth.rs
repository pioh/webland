//! Who may use the desktop: whoever can log in as the user it runs as.
//!
//! The page opens on a greeter, and nothing behind it answers until the
//! greeter is passed: the socket upgrade and every endpoint but the login need
//! a session cookie, and only a password PAM accepts gets one. The server runs
//! as one user, and PAM can only check that user's password without root
//! anyway (`unix_chkpwd`), so any other name is refused before PAM is asked.
//!
//! Guessing is slowed twice over. Attempts are heard one at a time, and every
//! failure takes the same time, so a wrong name and a wrong password look
//! alike and a guesser cannot run them in parallel. Every third failure in a
//! row locks the greeter for longer: 30 seconds, a minute, five, then fifteen.
//!
//! The session cookie is `HttpOnly`, so no script on the page can read it, and
//! `SameSite=Strict`, which keeps other sites from having it attached. But a
//! site is not an origin: cookies ignore the port, so any other web app on
//! `127.0.0.1` is the same site and would get it. So `Origin`, which a browser
//! always sends on a socket upgrade or a POST and a page cannot forge, is
//! checked on everything, the login included: a request that has one must come
//! from the host it was addressed to.
//!
//! Sessions live in memory. Restarting the server restarts the desktop, and
//! logs everyone out with it.
//!
//! Behind a reverse proxy that logs people in itself, the greeter is the wrong
//! door: the proxy knows who someone is, and the desktop's password is not
//! theirs to have. `WEBLAND_PROXY_WS` opens a second listener for the proxy
//! alone, and on it every request, the page included, has to carry the token
//! from `WEBLAND_PROXY_TOKEN_FILE` in `X-Webland-Proxy-Token`; the proxy says
//! who is asking in `X-Webland-User` and `X-Webland-User-Name`, and is only
//! believed with the token. That listener has no greeter and no cookies, and
//! the token means nothing on the greeter's, so whoever can reach one cannot
//! use the other's way in: nothing that reaches the proxy's port can guess the
//! password or lock its owner out with wrong ones.
//!
//! An account with no password (a service user in a container, say) cannot
//! pass PAM. For it, `WEBLAND_PASSWORD_FILE` names a file whose contents are
//! the password instead, and PAM is not asked at all. The file must belong to
//! the server's user and be closed to everyone else (mode `0600` or tighter),
//! or the server refuses to start; it is read again on every attempt, so
//! changing it takes effect without a restart.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Form;
use axum::extract::{Request, State};
use axum::http::header::{COOKIE, HOST, ORIGIN, RETRY_AFTER, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// The cookie a logged-in browser holds.
pub const COOKIE_NAME: &str = "webland_session";

/// The PAM service: a login, as at the console, so `nologin` and the account's
/// own rules apply.
const SERVICE: &str = "login";

/// How long every refused attempt takes, whatever refused it. Longer than PAM's
/// own failure delay, which is random and would otherwise show through.
const REFUSAL: Duration = Duration::from_secs(3);

/// Failures in a row before each lockout.
const STRIKES: u32 = 3;

/// The lockouts, in seconds, the last repeating. Capped so that whoever hammers
/// the greeter cannot keep the owner out for long either.
const LOCKOUTS: [u64; 4] = [30, 60, 300, 900];

/// Failures further apart than this start the count over.
const FORGET: Duration = Duration::from_secs(3600);

/// Who is at the other end of a request, as the server was told.
#[derive(Clone, Debug)]
pub struct Identity {
    /// A short, stable name: the proxy's for its users, `local` for a greeter
    /// login.
    pub key: String,
    /// What to call them.
    pub name: String,
}

/// The header carrying the proxy's token.
pub const PROXY_TOKEN: &str = "x-webland-proxy-token";
/// The proxy's name for who is asking.
pub const PROXY_USER: &str = "x-webland-user";
/// Their full name, percent-encoded.
pub const PROXY_USER_NAME: &str = "x-webland-user-name";

/// The reverse proxy allowed in by token: see the module documentation.
#[derive(Debug)]
pub struct Proxy {
    token_file: PathBuf,
    /// The cookie a front door that cannot add headers sends instead of the
    /// token (`WEBLAND_PROXY_COOKIE`; see [`crate::ticket`]), if one does.
    cookie: Option<String>,
    /// Where a page whose cookie is missing or out of date is sent to have it
    /// renewed (`WEBLAND_PROXY_REFRESH`), with `next` saying where it was.
    refresh: Option<String>,
}

impl Proxy {
    /// From `WEBLAND_PROXY_TOKEN_FILE`, or `None` when that is not set.
    ///
    /// # Errors
    /// When the file cannot be read, is empty, or is open to anyone else: the
    /// same rules as the password file's.
    pub fn from_env() -> std::io::Result<Option<Self>> {
        let Some(path) = std::env::var_os("WEBLAND_PROXY_TOKEN_FILE").filter(|p| !p.is_empty())
        else {
            return Ok(None);
        };
        Self::new(PathBuf::from(path)).map(Some)
    }

    /// For the token in this file.
    ///
    /// # Errors
    /// As [`Proxy::from_env`].
    pub fn new(token_file: PathBuf) -> std::io::Result<Self> {
        read_password(&token_file)?;
        tracing::info!(file = %token_file.display(), "proxy: token file");
        let setting = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let cookie = setting("WEBLAND_PROXY_COOKIE");
        // Only a path on this site: the address is sent back as a redirect.
        let refresh = setting("WEBLAND_PROXY_REFRESH")
            .filter(|path| path.starts_with('/') && !path.starts_with("//"));
        if let Some(cookie) = &cookie {
            tracing::info!(%cookie, refresh = ?refresh, "proxy: a signed cookie also lets people in");
        }
        Ok(Self {
            token_file,
            cookie,
            refresh,
        })
    }

    /// Who the signed cookie on this request vouches for, if it carries a
    /// valid one.
    fn ticket(&self, request: &Request) -> Option<Identity> {
        let name = self.cookie.as_deref()?;
        let value = request
            .headers()
            .get_all(COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))?;
        let key = read_password(&self.token_file).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let ticket = crate::ticket::verify(value, key.as_bytes(), now)?;
        Some(identity(&ticket.key, &ticket.name))
    }

    /// A page without a valid cookie goes to have one renewed; anything else
    /// is refused at once, since a cookie running out is not someone guessing.
    fn renew(&self, request: &Request) -> Response {
        let page = request.method() == axum::http::Method::GET
            && matches!(request.uri().path(), "/" | "/index.html");
        match (&self.refresh, page) {
            (Some(refresh), true) => {
                let here = request
                    .uri()
                    .path_and_query()
                    .map_or("/", axum::http::uri::PathAndQuery::as_str);
                let to = format!("{refresh}?next={}", crate::ticket::encode_component(here));
                (StatusCode::FOUND, [(axum::http::header::LOCATION, to)]).into_response()
            }
            _ => StatusCode::UNAUTHORIZED.into_response(),
        }
    }
}

/// The desktop's user, its sessions, and the record of failed logins.
#[derive(Debug)]
pub struct Auth {
    user: String,
    /// The password file standing in for PAM, if one is configured.
    password_file: Option<PathBuf>,
    sessions: Mutex<HashSet<String>>,
    /// Held for the whole of an attempt, which is what makes them one at a time.
    strikes: tokio::sync::Mutex<Strikes>,
}

impl Auth {
    /// For the user this process runs as.
    ///
    /// # Errors
    /// When that user has no name, or `WEBLAND_PASSWORD_FILE` names a file
    /// that cannot be read, is empty, or is open to anyone else.
    pub fn new() -> std::io::Result<Self> {
        let user = users::get_current_username()
            .and_then(|name| name.into_string().ok())
            .ok_or_else(|| std::io::Error::other("the current user has no name"))?;
        let password_file = std::env::var_os("WEBLAND_PASSWORD_FILE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if let Some(path) = &password_file {
            read_password(path)?;
            tracing::info!(file = %path.display(), "greeter: password file instead of PAM");
        }
        Ok(Self {
            user,
            password_file,
            sessions: Mutex::default(),
            strikes: tokio::sync::Mutex::default(),
        })
    }

    /// The name the greeter takes.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// A new session, and the id its cookie carries.
    pub(crate) fn open(&self) -> std::io::Result<String> {
        let mut bytes = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let id = bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone());
        Ok(id)
    }

    fn knows(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }
}

/// Failed logins in a row, and the lockout they have earned.
#[derive(Debug, Default)]
struct Strikes {
    failures: u32,
    last: Option<Instant>,
    locked_until: Option<Instant>,
}

impl Strikes {
    /// How long until an attempt is heard, if it has to wait.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .map(|until| until.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    fn failed(&mut self, now: Instant) {
        if self.last.is_some_and(|last| now - last > FORGET) {
            self.failures = 0;
        }
        self.failures += 1;
        self.last = Some(now);
        if self.failures.is_multiple_of(STRIKES) {
            let tier = (self.failures / STRIKES - 1) as usize;
            let seconds = LOCKOUTS[tier.min(LOCKOUTS.len() - 1)];
            self.locked_until = Some(now + Duration::from_secs(seconds));
        }
    }
}

/// What the greeter sends.
#[derive(serde::Deserialize)]
pub struct Login {
    username: String,
    password: String,
}

/// `POST /api/login`: a session cookie for the right password, `401` for a
/// wrong one, `429` with `Retry-After` while locked out.
pub async fn login(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Form(login): Form<Login>,
) -> Response {
    let mut strikes = auth.strikes.lock().await;
    let started = Instant::now();
    if let Some(wait) = strikes.wait(started) {
        return locked(wait);
    }
    let file = auth.password_file.clone();
    let passed = login.username == auth.user
        && tokio::task::spawn_blocking(move || match file {
            Some(path) => check_file(&path, &login.password),
            None => check(&login.username, &login.password),
        })
        .await
        .unwrap_or(false);
    if !passed {
        tokio::time::sleep_until((started + REFUSAL).into()).await;
        let now = Instant::now();
        strikes.failed(now);
        tracing::warn!(failures = strikes.failures, "greeter: login refused");
        return strikes
            .wait(now)
            .map_or_else(|| StatusCode::UNAUTHORIZED.into_response(), locked);
    }
    *strikes = Strikes::default();
    drop(strikes);

    let Ok(id) = auth.open() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    tracing::info!("greeter: logged in");
    let secure = headers
        .get(ORIGIN)
        .is_some_and(|origin| origin.as_bytes().starts_with(b"https://"));
    let cookie = format!(
        "{COOKIE_NAME}={id}; Path=/; HttpOnly; SameSite=Strict{}",
        if secure { "; Secure" } else { "" }
    );
    (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response()
}

/// Whether PAM takes this password for this user. Blocking: PAM's failure delay
/// is a sleep.
fn check(user: &str, password: &str) -> bool {
    let Ok(mut pam) = pam::Authenticator::with_password(SERVICE) else {
        tracing::error!(service = SERVICE, "could not start PAM");
        return false;
    };
    pam.get_handler().set_credentials(user, password);
    pam.authenticate().is_ok()
}

/// Whether the password matches the one in the file. Compared in constant
/// time, though the fixed refusal delay already hides how far it got.
fn check_file(path: &Path, password: &str) -> bool {
    match read_password(path) {
        Ok(expected) => {
            let (a, b) = (expected.as_bytes(), password.as_bytes());
            a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
        }
        Err(err) => {
            tracing::error!(file = %path.display(), %err, "greeter: password file unusable");
            false
        }
    }
}

/// The password in the file, without its trailing newline. Refused unless the
/// file is ours and nobody else can read or write it.
fn read_password(path: &Path) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != users::get_current_uid() || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "the password file must be ours and mode 0600 or tighter",
        ));
    }
    let mut text = String::new();
    (&file).take(4096).read_to_string(&mut text)?;
    let password = text.trim_end_matches(['\n', '\r']).to_string();
    if password.is_empty() {
        return Err(std::io::Error::other("the password file is empty"));
    }
    Ok(password)
}

fn locked(wait: Duration) -> Response {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(RETRY_AFTER, seconds.to_string())],
    )
        .into_response()
}

/// Middleware: pass the request on if it carries a session, refuse it if not.
pub async fn require(State(auth): State<Arc<Auth>>, mut request: Request, next: Next) -> Response {
    if presented(&request).is_some_and(|id| auth.knows(id)) {
        request.extensions_mut().insert(Identity {
            key: String::from("local"),
            name: String::from("local"),
        });
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// Middleware for the proxy's listener: pass on only a request carrying the
/// proxy's token, with the identity the proxy vouches for. A wrong token waits
/// as long as a wrong password does.
pub async fn require_proxy(
    State(proxy): State<Arc<Proxy>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(PROXY_TOKEN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let file = proxy.token_file.clone();
    let passed = match token {
        Some(token) => tokio::task::spawn_blocking(move || check_file(&file, &token))
            .await
            .unwrap_or(false),
        None => false,
    };
    if !passed {
        // No token, but perhaps the cookie a front door without headers sends.
        if proxy.cookie.is_some() && !request.headers().contains_key(PROXY_TOKEN) {
            let Some(identity) = proxy.ticket(&request) else {
                return proxy.renew(&request);
            };
            request.extensions_mut().insert(identity);
            return next.run(request).await;
        }
        tracing::warn!(path = %request.uri().path(), "proxy: request without the token refused");
        tokio::time::sleep(REFUSAL).await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let identity = proxied_identity(request.headers());
    request.extensions_mut().insert(identity);
    next.run(request).await
}

/// Who the proxy says is asking, from its headers.
fn proxied_identity(headers: &HeaderMap) -> Identity {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    identity(header(PROXY_USER), &percent_decode(header(PROXY_USER_NAME)))
}

/// An identity from what a proxy said. The key is kept to characters a log
/// line and a file name can carry; the name is kept printable.
fn identity(key: &str, name: &str) -> Identity {
    let key: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    let key = if key.is_empty() {
        String::from("proxy")
    } else {
        key
    };
    let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
    let name = name.trim().to_owned();
    Identity {
        name: if name.is_empty() { key.clone() } else { name },
        key,
    }
}

/// `%XX` escapes undone, as `encodeURIComponent` made them; anything that is
/// not a valid escape is kept as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex(hi), hex(lo))
        {
            #[allow(clippy::cast_possible_truncation)]
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Middleware: refuse a request made by a page on another origin.
pub async fn same_origin_only(request: Request, next: Next) -> Response {
    if same_origin(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Whether the page that made the request is on the host it was sent to.
///
/// No `Origin` is not a browser page, and the session alone decides. Behind a
/// proxy the host the browser addressed is `X-Forwarded-Host` (trunk's proxy
/// rewrites `Host`); a page cannot set either.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) else {
        return true;
    };
    let addressed = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(HOST))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim);
    // `null` (a sandboxed or opaque origin) has no host, and never matches.
    let from = origin.split_once("://").map(|(_, host)| host);
    from.is_some() && from == addressed
}

/// The session id in the request's cookies, if there is one.
fn presented(request: &Request) -> Option<&str> {
    request
        .headers()
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Strikes, check_file, percent_decode, proxied_identity, same_origin};
    use axum::http::HeaderMap;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn origin_must_be_the_addressed_host() {
        // The page itself, through trunk's proxy and straight to the backend.
        assert!(same_origin(&headers(&[
            ("origin", "http://127.0.0.1:3030"),
            ("host", "127.0.0.1"),
            ("x-forwarded-host", "127.0.0.1:3030"),
        ])));
        assert!(same_origin(&headers(&[
            ("origin", "http://127.0.0.1:9001"),
            ("host", "127.0.0.1:9001"),
        ])));
        // Not a browser page: the session decides.
        assert!(same_origin(&headers(&[("host", "127.0.0.1:9001")])));
        // Another site, including another name for the same machine.
        assert!(!same_origin(&headers(&[
            ("origin", "http://localhost:3030"),
            ("x-forwarded-host", "127.0.0.1:3030"),
        ])));
        assert!(!same_origin(&headers(&[
            ("origin", "https://evil.example"),
            ("host", "127.0.0.1:9001"),
        ])));
        assert!(!same_origin(&headers(&[
            ("origin", "null"),
            ("host", "127.0.0.1:9001"),
        ])));
    }

    #[test]
    fn the_proxy_names_who_is_asking() {
        let identity = proxied_identity(&headers(&[
            ("x-webland-user", "zoe.n"),
            ("x-webland-user-name", "Zo%C3%AB%20%C3%91%C3%BA%C3%B1ez"),
        ]));
        assert_eq!(identity.key, "zoe.n");
        assert_eq!(identity.name, "Zoë Ñúñez");
        // What cannot be a name in a log line is dropped, not trusted.
        let identity = proxied_identity(&headers(&[
            ("x-webland-user", "a b/../c\\d"),
            ("x-webland-user-name", "%0Aevil%0D"),
        ]));
        assert_eq!(identity.key, "ab..cd");
        assert_eq!(identity.name, "evil");
        assert_eq!(proxied_identity(&headers(&[])).key, "proxy");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    #[test]
    fn password_file_must_be_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("webland-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("password");
        std::fs::write(&path, "hunter2\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!check_file(&path, "hunter2"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_file(&path, "hunter2"));
        assert!(!check_file(&path, "hunter2\n"));
        assert!(!check_file(&path, "hunter"));
        assert!(!check_file(&path, ""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every third failure locks, each lockout longer up to the cap, and a
    /// failure long after the last starts the count over.
    #[test]
    fn lockouts_grow_and_are_forgotten() {
        let start = Instant::now();
        let mut strikes = Strikes::default();
        let mut lockouts = Vec::new();
        for n in 1..=18 {
            let now = start + Duration::from_secs(n);
            strikes.failed(now);
            lockouts.push(strikes.wait(now).map(|wait| wait.as_secs()));
            strikes.locked_until = None;
        }
        #[rustfmt::skip]
        assert_eq!(lockouts, [
            None, None, Some(30), None, None, Some(60), None, None, Some(300),
            None, None, Some(900), None, None, Some(900), None, None, Some(900),
        ]);

        let later = start + Duration::from_secs(18) + super::FORGET + Duration::from_secs(1);
        strikes.failed(later);
        assert_eq!(strikes.failures, 1);
        assert_eq!(strikes.wait(later), None);
    }
}
