//! Runtime state of the host's gateway: who owns which session, how much each
//! user has used today, rate limits, live connections and the request log.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{
    config::{mtime, User, Users},
    identity::TOKEN_LEN,
};

const RECENT: usize = 500;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Days since the epoch, UTC: limits reset at 00:00 UTC.
fn today() -> u64 {
    now_ms() / 86_400_000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Usage {
    pub day: u64,
    pub tokens: u64,
    pub usd: f64,
    pub prompts: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LogEntry {
    pub ts: u64,
    pub user: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    #[serde(default)]
    owners: HashMap<String, String>,
    #[serde(default)]
    usage: HashMap<String, Usage>,
    #[serde(default)]
    seen: HashMap<String, (u64, f64)>,
    #[serde(default)]
    blocked: HashSet<String>,
}

pub(crate) struct Conn {
    pub user: String,
    pub remote: String,
    pub since: u64,
    pub handle: iroh::endpoint::Connection,
}

#[derive(Default)]
struct Inner {
    p: Persisted,
    dirty_sessions: HashSet<String>,
    prompt_times: HashMap<String, VecDeque<Instant>>,
    conns: HashMap<u64, Conn>,
    recent: VecDeque<LogEntry>,
    state_dirty: bool,
}

pub(crate) struct Gate {
    users: RwLock<Users>,
    users_path: Option<PathBuf>,
    users_mtime: Mutex<Option<SystemTime>>,
    inner: Mutex<Inner>,
    state_path: PathBuf,
    log: Mutex<Option<std::fs::File>>,
    pub live: broadcast::Sender<String>,
    next_conn: AtomicU64,
}

pub(crate) enum Verdict {
    Ok,
    Deny(String),
}

impl Gate {
    pub fn new(users: Users, users_path: Option<PathBuf>, state_path: PathBuf, log_path: &Path) -> Self {
        let p: Persisted = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600); // it holds people's prompts
        }
        let log = opts
            .open(log_path)
            .map_err(|e| eprintln!("cannot open log {}: {e}", log_path.display()))
            .ok();
        let users_mtime = users_path.as_deref().and_then(mtime);
        Gate {
            users: RwLock::new(users),
            users_path,
            users_mtime: Mutex::new(users_mtime),
            inner: Mutex::new(Inner {
                p,
                ..Default::default()
            }),
            state_path,
            log: Mutex::new(log),
            live: broadcast::channel(256).0,
            next_conn: AtomicU64::new(1),
        }
    }

    // ---- users --------------------------------------------------------------

    pub fn user_by_token(&self, t: &[u8; TOKEN_LEN]) -> Option<User> {
        self.users.read().unwrap().by_token(t).cloned()
    }

    /// The current definition of a user (config may have been reloaded).
    pub fn user(&self, name: &str) -> Option<User> {
        self.users.read().unwrap().by_name(name).cloned()
    }

    /// Reload `delayed.toml` if it changed. A broken file keeps the old users.
    pub fn reload_if_changed(&self) {
        let Some(path) = &self.users_path else { return };
        let m = mtime(path);
        let mut last = self.users_mtime.lock().unwrap();
        if m == *last {
            return;
        }
        *last = m;
        match Users::load(path) {
            Ok(u) => {
                *self.users.write().unwrap() = u;
                println!("reloaded {}", path.display());
                // Users removed or blocked in the file lose their connections.
                let names: Vec<String> = {
                    let inner = self.inner.lock().unwrap();
                    inner.conns.values().map(|c| c.user.clone()).collect()
                };
                for n in names {
                    if self.user(&n).map_or(true, |u| u.blocked) {
                        self.kick(&n);
                    }
                }
            }
            Err(e) => eprintln!("ignoring broken {}: {e:#}", path.display()),
        }
    }

    pub fn is_blocked(&self, user: &User) -> bool {
        user.blocked || self.inner.lock().unwrap().p.blocked.contains(&user.name)
    }

    pub fn set_blocked(&self, name: &str, blocked: bool) {
        let mut inner = self.inner.lock().unwrap();
        if blocked {
            inner.p.blocked.insert(name.into());
        } else {
            inner.p.blocked.remove(name);
        }
        inner.state_dirty = true;
        drop(inner);
        if blocked {
            self.kick(name);
        }
    }

    // ---- connections --------------------------------------------------------

    pub fn add_conn(&self, user: &str, handle: iroh::endpoint::Connection) -> u64 {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let remote = handle.remote_id().fmt_short().to_string();
        self.inner.lock().unwrap().conns.insert(
            id,
            Conn {
                user: user.into(),
                remote,
                since: now_ms(),
                handle,
            },
        );
        id
    }

    pub fn remove_conn(&self, id: u64) {
        self.inner.lock().unwrap().conns.remove(&id);
    }

    /// Close every connection of a user. Returns how many were closed.
    pub fn kick(&self, name: &str) -> usize {
        let inner = self.inner.lock().unwrap();
        let mut n = 0;
        for c in inner.conns.values().filter(|c| c.user == name) {
            c.handle.close(1u32.into(), b"closed by host");
            n += 1;
        }
        n
    }

    // ---- sessions -----------------------------------------------------------

    pub fn owner(&self, session: &str) -> Option<String> {
        self.inner.lock().unwrap().p.owners.get(session).cloned()
    }

    pub fn owns(&self, user: &str, session: &str) -> bool {
        self.inner.lock().unwrap().p.owners.get(session).map(|o| o == user) == Some(true)
    }

    pub fn set_owner(&self, session: &str, user: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.p.owners.entry(session.into()).or_insert_with(|| user.into());
        inner.dirty_sessions.insert(session.into());
        inner.state_dirty = true;
    }

    pub fn mark_dirty(&self, session: &str) {
        self.inner.lock().unwrap().dirty_sessions.insert(session.into());
    }

    pub fn take_dirty_owned(&self) -> Vec<(String, String)> {
        let mut inner = self.inner.lock().unwrap();
        let dirty: Vec<String> = inner.dirty_sessions.drain().collect();
        dirty
            .into_iter()
            .filter_map(|s| inner.p.owners.get(&s).cloned().map(|o| (s, o)))
            .collect()
    }

    /// Record a session's running totals; the growth since last time is
    /// charged to its owner for today.
    pub fn record_totals(&self, session: &str, owner: &str, tokens: u64, usd: f64) {
        let mut inner = self.inner.lock().unwrap();
        let (pt, pu) = inner.p.seen.get(session).copied().unwrap_or((0, 0.0));
        let (dt, du) = (tokens.saturating_sub(pt), (usd - pu).max(0.0));
        inner.p.seen.insert(session.into(), (tokens.max(pt), usd.max(pu)));
        if dt == 0 && du == 0.0 {
            return;
        }
        let u = inner.p.usage.entry(owner.into()).or_default();
        if u.day != today() {
            *u = Usage {
                day: today(),
                ..Default::default()
            };
        }
        u.tokens += dt;
        u.usd += du;
        inner.state_dirty = true;
    }

    /// Charge tokens directly to a user (used by the model relay, which has no
    /// OpenCode session to read totals from).
    pub fn charge(&self, name: &str, tokens: u64, usd: f64) {
        if tokens == 0 && usd == 0.0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let u = inner.p.usage.entry(name.into()).or_default();
        if u.day != today() {
            *u = Usage {
                day: today(),
                ..Default::default()
            };
        }
        u.tokens += tokens;
        u.usd += usd;
        inner.state_dirty = true;
    }

    pub fn usage(&self, name: &str) -> Usage {
        let inner = self.inner.lock().unwrap();
        match inner.p.usage.get(name) {
            Some(u) if u.day == today() => u.clone(),
            _ => Usage {
                day: today(),
                ..Default::default()
            },
        }
    }

    /// Check limits before a prompt and count it if allowed.
    pub fn admit_prompt(&self, user: &User) -> Verdict {
        if user.admin {
            return Verdict::Ok;
        }
        let used = self.usage(&user.name);
        if let Some(max) = user.daily_tokens {
            if used.tokens >= max {
                return Verdict::Deny(format!(
                    "daily token limit reached ({} of {max}); resets 00:00 UTC",
                    used.tokens
                ));
            }
        }
        if let Some(max) = user.daily_usd {
            if used.usd >= max {
                return Verdict::Deny(format!(
                    "daily spend limit reached (${:.2} of ${max:.2}); resets 00:00 UTC",
                    used.usd
                ));
            }
        }
        let mut inner = self.inner.lock().unwrap();
        if let Some(rpm) = user.prompts_per_minute {
            let q = inner.prompt_times.entry(user.name.clone()).or_default();
            let cutoff = Instant::now() - Duration::from_secs(60);
            while q.front().is_some_and(|t| *t < cutoff) {
                q.pop_front();
            }
            if q.len() as u32 >= rpm {
                return Verdict::Deny(format!("rate limit: {rpm} prompts per minute"));
            }
            q.push_back(Instant::now());
        }
        let u = inner.p.usage.entry(user.name.clone()).or_default();
        if u.day != today() {
            *u = Usage {
                day: today(),
                ..Default::default()
            };
        }
        u.prompts += 1;
        inner.state_dirty = true;
        Verdict::Ok
    }

    // ---- log ----------------------------------------------------------------

    pub fn log(&self, e: LogEntry) {
        let line = serde_json::to_string(&e).unwrap_or_default();
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{line}");
        }
        let _ = self.live.send(line);
        let mut inner = self.inner.lock().unwrap();
        if inner.recent.len() >= RECENT {
            inner.recent.pop_front();
        }
        inner.recent.push_back(e);
    }

    // ---- dashboard ----------------------------------------------------------

    pub fn snapshot(&self) -> serde_json::Value {
        let users: Vec<User> = {
            let mut v: Vec<User> = self.users.read().unwrap().all().cloned().collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let usage: Vec<Usage> = users.iter().map(|u| self.usage(&u.name)).collect();
        let inner = self.inner.lock().unwrap();
        let users_json: Vec<_> = users
            .iter()
            .zip(usage)
            .map(|(u, used)| {
                let conns: Vec<_> = inner
                    .conns
                    .values()
                    .filter(|c| c.user == u.name)
                    .map(|c| serde_json::json!({"remote": c.remote, "since": c.since}))
                    .collect();
                let sessions = inner.p.owners.values().filter(|o| **o == u.name).count();
                serde_json::json!({
                    "name": u.name,
                    "admin": u.admin,
                    "blocked": u.blocked || inner.p.blocked.contains(&u.name),
                    "blocked_in_config": u.blocked,
                    "connections": conns,
                    "sessions": sessions,
                    "today": used,
                    "limits": {
                        "models": u.models,
                        "default_model": u.default_model,
                        "variants": u.variants,
                        "daily_tokens": u.daily_tokens,
                        "daily_usd": u.daily_usd,
                        "prompts_per_minute": u.prompts_per_minute,
                        "workdir": u.workdir,
                        "shell": u.shell,
                        "files": u.files,
                    },
                })
            })
            .collect();
        serde_json::json!({
            "users": users_json,
            "recent": inner.recent.iter().rev().take(200).collect::<Vec<_>>(),
        })
    }

    pub fn save_if_dirty(&self) {
        let json = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.state_dirty {
                return;
            }
            inner.state_dirty = false;
            serde_json::to_string_pretty(&inner.p).unwrap_or_default()
        };
        if let Err(e) = crate::identity::write_private(&self.state_path, &json) {
            eprintln!("cannot save state: {e:#}");
        }
    }
}
