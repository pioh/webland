//! Who came and went, and which windows opened and closed at whose hand: a
//! journal for the page that lists the windows (`GET /api/audit`).
//!
//! Kept as JSON lines, a file a day (`YYYY-MM-DD.jsonl`, UTC) in
//! `WEBLAND_AUDIT_DIR`, or `webland/audit` under the XDG state directory.
//! Days older than [`KEEP_DAYS`] are deleted.
//!
//! Windows are what the compositor announces as windows: menus and tooltips
//! are not, dialogs are. Who opened or closed one is whoever asked for it
//! last, through the API, the launcher or a page, if the window came or went
//! soon enough after; otherwise the application did it itself.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use webland_core::SurfaceId;
use webland_protocol::ServerMessage;

use crate::auth::Identity;

/// The journal's own note of a window's first new title, never served.
const TITLED: &str = "titled";

/// How many days of the journal are kept.
const KEEP_DAYS: u64 = 90;

const DAY_MS: u64 = 86_400_000;

/// How long after a request a new window is taken to be its answer: an
/// application started cold takes a few seconds to show one.
const OPEN_WAIT: Duration = Duration::from_secs(15);

/// How long after a request a window going is taken to be its answer.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// How long a new window waits for its title before it is written down
/// without one.
const TITLE_WAIT: Duration = Duration::from_secs(1);

/// How long after it opened a window's first new title is taken for the one
/// it opened with. Chrome names a new window "Untitled" until its page has
/// loaded, which takes longer than an event should wait.
const RENAME_WAIT: Duration = Duration::from_secs(30);

/// Windows that appear this soon after the server starts were there before
/// it: the applications it starts, putting their windows back.
const STARTING: Duration = Duration::from_secs(30);

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Event {
    /// When, in milliseconds since the Unix epoch.
    pub at: u64,
    /// `joined`, `left`, `opened` or `closed`.
    #[serde(rename = "event")]
    pub kind: String,
    /// Who did it, if a person or an agent did.
    pub who: Option<Who>,
    /// Whether `who` is an agent rather than a person.
    #[serde(default)]
    pub agent: bool,
    /// The window it was about: for a viewer, the one window it shows.
    pub window: Option<Window>,
    /// How: `page`, `api`, `launcher`, `app` or `start`.
    pub via: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Who {
    pub key: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub id: u64,
    pub title: String,
}

impl From<&Identity> for Who {
    fn from(identity: &Identity) -> Self {
        Self {
            key: identity.key.clone(),
            name: identity.name.clone(),
        }
    }
}

/// A request that a window may be the answer to.
struct Asked {
    when: Instant,
    who: Who,
    agent: bool,
    via: &'static str,
}

/// A window announced and not yet written down, waiting for its title.
struct Opening {
    since: Instant,
    at: u64,
    asked: Option<Asked>,
}

#[derive(Default)]
struct State {
    /// Requests for a window, oldest first.
    opening: Vec<Asked>,
    /// Requests to close a window, by its id.
    closing: HashMap<u64, Asked>,
    /// Windows announced, waiting for a title.
    announced: HashMap<u64, Opening>,
    /// Every window written down as open, with its title.
    open: HashMap<u64, String>,
    /// The day old files were last looked for.
    pruned: String,
    /// Windows written down as opened, until their first new title.
    renaming: HashMap<u64, Instant>,
    /// When the last event was written: see `write`.
    last_at: u64,
}

pub struct Audit {
    dir: PathBuf,
    started: Instant,
    state: Mutex<State>,
}

static AUDIT: OnceLock<Option<Audit>> = OnceLock::new();

/// The journal, if there is anywhere to keep it. Never under test: the
/// server's tests connect pages of their own, and would write them into the
/// journal of whoever runs them.
pub fn audit() -> Option<&'static Audit> {
    if cfg!(test) {
        return None;
    }
    AUDIT
        .get_or_init(|| {
            let dir = default_dir()?;
            if let Err(err) = private_dir(&dir) {
                tracing::warn!(%err, dir = %dir.display(), "audit: no directory for the journal");
                return None;
            }
            tracing::info!(dir = %dir.display(), "audit: journal");
            Some(Audit::new(dir))
        })
        .as_ref()
}

/// A page asked for something that opens or closes a window.
pub fn heard(identity: &Identity, agent: bool, message: &webland_protocol::ClientMessage) {
    use webland_protocol::ClientMessage;
    let Some(audit) = audit() else {
        return;
    };
    match message {
        ClientMessage::Launch { .. } | ClientMessage::Run { .. } => {
            audit.asked_open(identity, agent, "launcher");
        }
        ClientMessage::CloseSurface { id } => audit.asked_close(identity, agent, id.0, "page"),
        _ => {}
    }
}

/// A page went: see [`Audit::left`].
pub fn left(identity: &Identity, window: Option<SurfaceId>, agent: bool) {
    if let Some(audit) = audit() {
        audit.left(identity, window, agent);
    }
}

/// The journal's directory, made if need be, ours and closed to everyone else:
/// it names people and the windows they had open.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != users::get_current_uid() {
        return Err(std::io::Error::other("not a directory of our own"));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether a file name is one of the journal's days: `YYYY-MM-DD.jsonl`.
fn day_file(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    let bytes = stem.as_bytes();
    (bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        }))
    .then_some(stem)
}

fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("WEBLAND_AUDIT_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|d| !d.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(state.join("webland/audit"))
}

/// The UTC day `ms` falls on, as `YYYY-MM-DD`: the civil-from-days
/// conversion of H. Hinnant's "chrono-Compatible Low-Level Date Algorithms".
fn day(ms: u64) -> String {
    let days = i64::try_from(ms / DAY_MS).unwrap_or(i64::MAX / 2);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

impl Audit {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            started: Instant::now(),
            state: Mutex::new(State::default()),
        }
    }

    /// A viewer connected, showing `window` alone if it asked for one.
    pub fn joined(&self, identity: &Identity, window: Option<SurfaceId>, agent: bool) {
        self.viewer("joined", identity, window, agent);
    }

    /// A viewer disconnected.
    pub fn left(&self, identity: &Identity, window: Option<SurfaceId>, agent: bool) {
        self.viewer("left", identity, window, agent);
    }

    fn viewer(&self, event: &str, identity: &Identity, window: Option<SurfaceId>, agent: bool) {
        let window = window.map(|SurfaceId(id)| Window {
            id,
            title: self.title(id),
        });
        self.write(&Event {
            at: now_ms(),
            kind: event.to_owned(),
            who: Some(identity.into()),
            agent,
            window,
            via: String::from("page"),
        });
    }

    /// Someone asked for a new window, through `via`.
    pub fn asked_open(&self, identity: &Identity, agent: bool, via: &'static str) {
        let mut state = self.lock();
        state
            .opening
            .retain(|asked| asked.when.elapsed() < OPEN_WAIT);
        state.opening.push(Asked {
            when: Instant::now(),
            who: identity.into(),
            agent,
            via,
        });
    }

    /// Someone asked window `id` to close, through `via`.
    pub fn asked_close(&self, identity: &Identity, agent: bool, id: u64, via: &'static str) {
        let mut state = self.lock();
        state
            .closing
            .retain(|_, asked| asked.when.elapsed() < CLOSE_WAIT);
        state.closing.insert(
            id,
            Asked {
                when: Instant::now(),
                who: identity.into(),
                agent,
                via,
            },
        );
    }

    /// What the compositor told the browsers: windows coming, going and
    /// being named.
    pub fn observe(&self, message: &ServerMessage) {
        let mut written = Vec::new();
        {
            let mut state = self.lock();
            match message {
                ServerMessage::SurfaceCreated(created) if created.parent.is_none() => {
                    let id = created.id.0;
                    // Announced again for every page that joins: only the
                    // first time is news.
                    if !state.open.contains_key(&id) && !state.announced.contains_key(&id) {
                        state
                            .opening
                            .retain(|asked| asked.when.elapsed() < OPEN_WAIT);
                        let asked = (!state.opening.is_empty()).then(|| state.opening.remove(0));
                        state.announced.insert(
                            id,
                            Opening {
                                since: Instant::now(),
                                at: now_ms(),
                                asked,
                            },
                        );
                    }
                }
                ServerMessage::SurfaceTitle { id, title } => {
                    if let Some(open) = state.open.get_mut(&id.0) {
                        let renamed = open != title && !title.is_empty();
                        open.clone_from(title);
                        if renamed
                            && let Some(since) = state.renaming.remove(&id.0)
                            && since.elapsed() < RENAME_WAIT
                        {
                            // Not an event of its own: `read` puts the title
                            // on the window's `opened` and leaves this out.
                            written.push(Event {
                                at: now_ms(),
                                kind: String::from(TITLED),
                                who: None,
                                agent: false,
                                window: Some(Window {
                                    id: id.0,
                                    title: title.clone(),
                                }),
                                via: String::from("app"),
                            });
                        }
                    } else if let Some(opening) = state.announced.remove(&id.0) {
                        written.push(self.opened(&mut state, id.0, title.clone(), opening));
                    }
                }
                ServerMessage::SurfaceDestroyed { id } => {
                    let id = id.0;
                    state.renaming.remove(&id);
                    let opening = state.announced.remove(&id);
                    let title = match (state.open.remove(&id), opening) {
                        (Some(title), _) => Some(title),
                        // Gone before it had a title: written down as opened
                        // too, or its closing would come from nowhere.
                        (None, Some(opening)) => {
                            written.push(self.opened(&mut state, id, String::new(), opening));
                            state.open.remove(&id)
                        }
                        (None, None) => None,
                    };
                    if let Some(title) = title {
                        let asked = state
                            .closing
                            .remove(&id)
                            .filter(|asked| asked.when.elapsed() < CLOSE_WAIT);
                        written.push(Event {
                            at: now_ms(),
                            kind: String::from("closed"),
                            agent: asked.as_ref().is_some_and(|asked| asked.agent),
                            via: asked.as_ref().map_or("app", |asked| asked.via).to_owned(),
                            who: asked.map(|asked| asked.who),
                            window: Some(Window { id, title }),
                        });
                    }
                }
                _ => {}
            }
            written.extend(self.untitled(&mut state));
        }
        for event in &written {
            self.write(event);
        }
    }

    /// Write down the windows that have waited [`TITLE_WAIT`] for a title
    /// without one; called often enough when nothing else is happening.
    pub fn tick(&self) {
        let written = self.untitled(&mut self.lock());
        for event in &written {
            self.write(event);
        }
    }

    fn untitled(&self, state: &mut State) -> Vec<Event> {
        let late: Vec<u64> = state
            .announced
            .iter()
            .filter(|(_, opening)| opening.since.elapsed() >= TITLE_WAIT)
            .map(|(id, _)| *id)
            .collect();
        late.into_iter()
            .filter_map(|id| {
                let opening = state.announced.remove(&id)?;
                Some(self.opened(state, id, String::new(), opening))
            })
            .collect()
    }

    fn opened(&self, state: &mut State, id: u64, title: String, opening: Opening) -> Event {
        state.open.insert(id, title.clone());
        state
            .renaming
            .retain(|_, since| since.elapsed() < RENAME_WAIT);
        state.renaming.insert(id, Instant::now());
        let starting = opening.since.duration_since(self.started) < STARTING;
        let via = match &opening.asked {
            Some(asked) => asked.via,
            None if starting => "start",
            None => "app",
        };
        Event {
            at: opening.at,
            kind: String::from("opened"),
            agent: opening.asked.as_ref().is_some_and(|asked| asked.agent),
            who: opening.asked.map(|asked| asked.who),
            window: Some(Window { id, title }),
            via: via.to_owned(),
        }
    }

    fn title(&self, id: u64) -> String {
        self.lock().open.get(&id).cloned().unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The days kept, newest first, as their file names' stems.
    fn days(&self) -> Vec<String> {
        let mut days: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                day_file(&name).map(str::to_owned)
            })
            .collect();
        days.sort_unstable_by(|a, b| b.cmp(a));
        days
    }

    fn write(&self, event: &Event) {
        // One writer at a time, so the pruning and the append agree.
        let mut state = self.lock();
        // No two events at the same millisecond, so `at` is a cursor that
        // pages neither skip nor repeat: a page of events and the next one,
        // `before` the oldest shown, meet exactly.
        let mut event = event.clone();
        event.at = event.at.max(state.last_at + 1);
        state.last_at = event.at;
        let Ok(mut line) = serde_json::to_string(&event) else {
            return;
        };
        line.push('\n');
        let today = day(event.at);
        if state.pruned != today {
            let oldest = day(event.at.saturating_sub(KEEP_DAYS * DAY_MS));
            for old in self.days().into_iter().filter(|stem| *stem < oldest) {
                let _ = std::fs::remove_file(self.dir.join(format!("{old}.jsonl")));
            }
            state.pruned.clone_from(&today);
        }
        let path = self.dir.join(format!("{today}.jsonl"));
        let appended = open_day(&path).and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(err) = appended {
            tracing::warn!(%err, "audit: could not write the journal");
        }
    }

    /// Events from `since` (milliseconds since the epoch) up to, not
    /// including, `before`, newest first, at most `limit` of them.
    ///
    /// Reads the files as they are, without holding up the writers: a line
    /// being written as it is read does not parse and is left out.
    pub fn read(&self, since: u64, before: Option<u64>, limit: usize) -> Vec<Event> {
        let before = before.unwrap_or(u64::MAX);
        let (first, last) = (day(since), day(before.saturating_sub(1)));
        let mut events = Vec::new();
        // A window's first new titles, by window: see [`RENAME_WAIT`]. Ids
        // start again when the server does, so an id alone is not a window.
        let mut titles: HashMap<u64, Vec<(u64, String)>> = HashMap::new();
        for stem in self.days() {
            if stem > last {
                continue;
            }
            if stem < first || events.len() >= limit {
                break;
            }
            let mut found = Vec::new();
            for event in lines(&self.dir.join(format!("{stem}.jsonl"))) {
                if event.kind == TITLED {
                    if let Some(window) = event.window {
                        titles
                            .entry(window.id)
                            .or_default()
                            .push((event.at, window.title));
                    }
                } else if event.at >= since && event.at < before {
                    found.push(event);
                }
            }
            found.reverse();
            events.extend(found);
        }
        for event in &mut events {
            let wait = u64::try_from(RENAME_WAIT.as_millis()).unwrap_or(u64::MAX);
            if event.kind == "opened"
                && let Some(window) = event.window.as_mut()
                && let Some((_, title)) = titles.get(&window.id).and_then(|titles| {
                    titles
                        .iter()
                        .find(|(at, _)| (event.at..=event.at.saturating_add(wait)).contains(at))
                })
            {
                window.title.clone_from(title);
            }
        }
        events.sort_by_key(|event| std::cmp::Reverse(event.at));
        events.truncate(limit);
        events
    }
}

/// What `GET /api/audit` takes: events from `since` and before `before`
/// (milliseconds since the epoch), at most `limit` (200 if not said, never
/// more than 1000).
#[derive(serde::Deserialize)]
pub struct Query {
    since: Option<u64>,
    before: Option<u64>,
    limit: Option<usize>,
}

/// `GET /api/audit`: the journal, newest first; `before` set to the oldest
/// one shown gives the page of events before it.
pub async fn get(
    axum::extract::Query(query): axum::extract::Query<Query>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let Some(audit) = audit() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let since = query.since.unwrap_or(0);
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let before = query.before;
    match tokio::task::spawn_blocking(move || audit.read(since, before, limit)).await {
        Ok(events) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            axum::Json(events),
        )
            .into_response(),
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// A day's file for appending, `0600`, and never one a link points at.
fn open_day(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(std::io::Error::other("not a plain file"));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn lines(path: &Path) -> Vec<Event> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Vec::new();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use webland_core::{Rect, Size};
    use webland_protocol::{Anchor, SurfaceCreated};

    fn person(key: &str) -> Identity {
        Identity {
            key: key.to_owned(),
            name: format!("{key} name"),
        }
    }

    fn created(id: u64, parent: Option<u64>) -> ServerMessage {
        ServerMessage::SurfaceCreated(SurfaceCreated {
            id: SurfaceId(id),
            size: Size {
                width: 100,
                height: 100,
            },
            content: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            parent: parent.map(|parent| Anchor {
                parent: SurfaceId(parent),
                x: 0,
                y: 0,
            }),
            decorated: false,
            floating: false,
            transient_for: None,
            scale: 120,
            overlay: None,
        })
    }

    fn title(id: u64, title: &str) -> ServerMessage {
        ServerMessage::SurfaceTitle {
            id: SurfaceId(id),
            title: title.to_owned(),
        }
    }

    #[test]
    fn the_journal_is_private_and_reads_only_its_days() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("webland-audit-own-{}", std::process::id()));
        private_dir(&dir).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        std::fs::write(dir.join("2026-12-16.jsonl"), "").unwrap();
        std::fs::set_permissions(
            dir.join("2026-12-16.jsonl"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        drop(open_day(&dir.join("2026-12-16.jsonl")).unwrap());
        assert_eq!(mode(&dir.join("2026-12-16.jsonl")), 0o600);
        // A link where a day should be is neither written nor read.
        std::os::unix::fs::symlink("/etc/hostname", dir.join("2026-12-17.jsonl")).unwrap();
        assert!(open_day(&dir.join("2026-12-17.jsonl")).is_err());
        assert_eq!(day_file("2026-12-17.jsonl"), Some("2026-12-17"));
        assert_eq!(day_file("2026-1x-17.jsonl"), None);
        assert_eq!(day_file("../a/b/c.jsonl"), None);
        assert_eq!(
            Audit::new(dir.clone()).days(),
            vec![String::from("2026-12-16")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn days_are_utc_dates() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(951_782_400_000), "2000-02-29");
        assert_eq!(day(1_797_442_314_418), "2026-12-16");
        assert_eq!(day(4_102_444_799_000), "2099-12-31");
    }

    #[test]
    fn old_days_are_deleted() {
        let dir = std::env::temp_dir().join(format!("webland-audit-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("2000-01-01.jsonl"), "").unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        let audit = Audit::new(dir.clone());
        audit.joined(&person("ann"), None, false);
        assert!(!dir.join("2000-01-01.jsonl").exists());
        assert!(dir.join("notes.txt").exists());
        assert_eq!(audit.days(), vec![day(now_ms())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn who_came_and_what_opened_and_closed() {
        let dir = std::env::temp_dir().join(format!("webland-audit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut audit = Audit::new(dir.clone());
        audit.started -= STARTING;
        let ann = person("ann");

        audit.joined(&ann, None, false);
        // Already open when the server started: the application's own.
        audit.observe(&created(1, None));
        audit.observe(&title(1, "Mail"));
        // Asked for, then announced, then announced again for a new page.
        audit.asked_open(&ann, false, "api");
        audit.observe(&created(2, None));
        audit.observe(&title(2, "Untitled"));
        audit.observe(&title(2, "News"));
        audit.observe(&title(2, "News, later"));
        audit.observe(&created(2, None));
        // A menu is not a window.
        audit.observe(&created(3, Some(2)));
        audit.asked_close(&ann, false, 2, "page");
        audit.observe(&ServerMessage::SurfaceDestroyed { id: SurfaceId(2) });
        audit.observe(&ServerMessage::SurfaceDestroyed { id: SurfaceId(1) });
        audit.left(&ann, Some(SurfaceId(2)), false);

        let mut events = audit.read(0, None, 100);
        events.reverse();
        let summary: Vec<(String, Option<String>, Option<u64>, String)> = events
            .iter()
            .map(|e| {
                (
                    e.kind.clone(),
                    e.who.as_ref().map(|who| who.key.clone()),
                    e.window.as_ref().map(|window| window.id),
                    e.via.clone(),
                )
            })
            .collect();
        let ann = Some(String::from("ann"));
        assert_eq!(
            summary,
            vec![
                ("joined".into(), ann.clone(), None, "page".into()),
                ("opened".into(), None, Some(1), "app".into()),
                ("opened".into(), ann.clone(), Some(2), "api".into()),
                ("closed".into(), ann.clone(), Some(2), "page".into()),
                ("closed".into(), None, Some(1), "app".into()),
                ("left".into(), ann, Some(2), "page".into()),
            ]
        );
        assert_eq!(events[2].window.as_ref().unwrap().title, "News");
        // Every event its own millisecond, so pages meet exactly.
        let mut at: Vec<u64> = events.iter().map(|event| event.at).collect();
        at.dedup();
        assert_eq!(at.len(), events.len());
        // Newest first, and the page before the oldest one shown.
        let newest = audit.read(0, None, 2);
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[0], events[5]);
        assert_eq!(audit.read(0, Some(events[0].at), 100), Vec::new());
        assert_eq!(audit.read(events[5].at + 1, None, 100), Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
