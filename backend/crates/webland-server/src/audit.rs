//! Who came and went, and which windows opened and closed at whose hand: a
//! journal for the page that lists the windows (`GET /api/audit`).
//!
//! Kept as JSON lines in `WEBLAND_AUDIT_FILE`, or `webland/audit.jsonl` under
//! the XDG state directory. At [`ROTATE_AT`] the file becomes `<file>.1`,
//! replacing the one before, so at most twice that is ever kept.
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

/// The size at which the journal starts a new file.
const ROTATE_AT: u64 = 2 * 1024 * 1024;

/// How long after a request a new window is taken to be its answer: an
/// application started cold takes a few seconds to show one.
const OPEN_WAIT: Duration = Duration::from_secs(15);

/// How long after a request a window going is taken to be its answer.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// How long a new window waits for its title before it is written down
/// without one.
const TITLE_WAIT: Duration = Duration::from_secs(3);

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
}

pub struct Audit {
    file: PathBuf,
    started: Instant,
    state: Mutex<State>,
}

static AUDIT: OnceLock<Option<Audit>> = OnceLock::new();

/// The journal, if there is anywhere to keep it.
pub fn audit() -> Option<&'static Audit> {
    AUDIT
        .get_or_init(|| {
            let file = default_file()?;
            if let Some(dir) = file.parent()
                && let Err(err) = std::fs::create_dir_all(dir)
            {
                tracing::warn!(%err, dir = %dir.display(), "audit: no directory for the journal");
                return None;
            }
            tracing::info!(file = %file.display(), "audit: journal");
            Some(Audit::new(file))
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

fn default_file() -> Option<PathBuf> {
    if let Some(file) = std::env::var_os("WEBLAND_AUDIT_FILE").filter(|f| !f.is_empty()) {
        return Some(PathBuf::from(file));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|d| !d.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(state.join("webland/audit.jsonl"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

impl Audit {
    fn new(file: PathBuf) -> Self {
        Self {
            file,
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
                        open.clone_from(title);
                    } else if let Some(opening) = state.announced.remove(&id.0) {
                        written.push(self.opened(&mut state, id.0, title.clone(), opening));
                    }
                }
                ServerMessage::SurfaceDestroyed { id } => {
                    let id = id.0;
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
            // Windows that never got a title are written down without one.
            let late: Vec<u64> = state
                .announced
                .iter()
                .filter(|(_, opening)| opening.since.elapsed() >= TITLE_WAIT)
                .map(|(id, _)| *id)
                .collect();
            for id in late {
                if let Some(opening) = state.announced.remove(&id) {
                    written.push(self.opened(&mut state, id, String::new(), opening));
                }
            }
        }
        for event in &written {
            self.write(event);
        }
    }

    fn opened(&self, state: &mut State, id: u64, title: String, opening: Opening) -> Event {
        state.open.insert(id, title.clone());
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

    fn rotated(&self) -> PathBuf {
        let mut name = self.file.clone().into_os_string();
        name.push(".1");
        PathBuf::from(name)
    }

    fn write(&self, event: &Event) {
        let Ok(mut line) = serde_json::to_string(event) else {
            return;
        };
        line.push('\n');
        // One writer at a time, so the rotation and the append agree.
        let _state = self.lock();
        if std::fs::metadata(&self.file).is_ok_and(|meta| meta.len() >= ROTATE_AT)
            && let Err(err) = std::fs::rename(&self.file, self.rotated())
        {
            tracing::warn!(%err, "audit: could not rotate the journal");
        }
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(err) = appended {
            tracing::warn!(%err, "audit: could not write the journal");
        }
    }

    /// Events from `since` on (milliseconds since the epoch), oldest first,
    /// at most `limit` of them, the newest if there are more.
    pub fn read(&self, since: u64, limit: usize) -> Vec<Event> {
        let _state = self.lock();
        let mut events: Vec<Event> = [self.rotated(), self.file.clone()]
            .iter()
            .flat_map(|path| lines(path))
            .filter(|event| event.at >= since)
            .collect();
        let skip = events.len().saturating_sub(limit);
        events.drain(..skip);
        events
    }
}

/// What `GET /api/audit` takes: events from `since` (milliseconds since the
/// epoch), at most `limit` (200 if not said, never more than 1000).
#[derive(serde::Deserialize)]
pub struct Query {
    since: Option<u64>,
    limit: Option<usize>,
}

/// `GET /api/audit`: the journal, oldest first.
pub async fn get(
    axum::extract::Query(query): axum::extract::Query<Query>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let Some(audit) = audit() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let since = query.since.unwrap_or(0);
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    match tokio::task::spawn_blocking(move || audit.read(since, limit)).await {
        Ok(events) => axum::Json(events).into_response(),
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn lines(path: &Path) -> Vec<Event> {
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
    fn who_came_and_what_opened_and_closed() {
        let dir = std::env::temp_dir().join(format!("webland-audit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut audit = Audit::new(dir.join("audit.jsonl"));
        audit.started -= STARTING;
        let ann = person("ann");

        audit.joined(&ann, None, false);
        // Already open when the server started: the application's own.
        audit.observe(&created(1, None));
        audit.observe(&title(1, "Mail"));
        // Asked for, then announced, then announced again for a new page.
        audit.asked_open(&ann, false, "api");
        audit.observe(&created(2, None));
        audit.observe(&title(2, "News"));
        audit.observe(&created(2, None));
        // A menu is not a window.
        audit.observe(&created(3, Some(2)));
        audit.asked_close(&ann, false, 2, "page");
        audit.observe(&ServerMessage::SurfaceDestroyed { id: SurfaceId(2) });
        audit.observe(&ServerMessage::SurfaceDestroyed { id: SurfaceId(1) });
        audit.left(&ann, Some(SurfaceId(2)), false);

        let events = audit.read(0, 100);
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
        assert_eq!(audit.read(0, 2).len(), 2);
        assert_eq!(audit.read(events[5].at + 1, 100), Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
