//! Config file, per-session state files, and the hook-owned timer state.
//!
//! Each running wrapper owns two files in the runtime dir:
//!   <pid>.json        written by the wrapper: what `status` shows
//!   <pid>.hooks.json  written by `electric-sheep hook`: session id and
//!                     pending /loop and cron timers

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

pub fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("electric-sheep-{}", unsafe { libc::getuid() })));
    let dir = if base.ends_with(format!("electric-sheep-{}", unsafe { libc::getuid() })) {
        base
    } else {
        base.join("electric-sheep")
    };
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("electric-sheep/config.toml")
}

/// Where things that must outlive a reboot go: the journal, drafts of
/// sleeping sessions. The runtime dir is under the temp dir and is not kept.
pub fn state_dir() -> PathBuf {
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state"))
        .join("electric-sheep");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn shim_dir() -> PathBuf {
    home().join(".local/share/electric-sheep/bin")
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Hibernate after this many minutes without screen or keyboard activity.
    pub idle_minutes: f64,
    /// Set to false to keep wrapping sessions but never hibernate them.
    pub enabled: bool,
    /// Sessions whose working directory starts with one of these never sleep.
    pub exclude_dirs: Vec<String>,
    /// The real claude binary; found on PATH when unset.
    pub real_claude: Option<String>,
    /// The real pi binary; found on PATH when unset.
    pub real_pi: Option<String>,
    /// The real codex binary; found on PATH when unset.
    pub real_codex: Option<String>,
    /// Compact a big sleeping conversation before its prompt cache expires,
    /// as Claude does to an idle one it still has open.
    pub compact_while_asleep: bool,
    /// Sleep with unsent text in the prompt, show it on the sleep screen and
    /// put it back on wake; false keeps such a session awake.
    pub sleep_with_draft: bool,
    /// The shorter wait, used instead of `idle_minutes` when the session's
    /// process tree is over `rss_cap_mb` or the machine is short on memory.
    pub pressure_idle_minutes: f64,
    /// A session whose processes hold more than this sleeps after the
    /// shorter wait. 0 turns the check off.
    pub rss_cap_mb: u64,
    /// macOS memory pressure (1 normal, 2 warn, 4 critical) at or above
    /// which idle sessions sleep after the shorter wait. 0 turns it off.
    pub pressure_level: u32,
    /// Less swap than this left also counts as short on memory. 0 turns it off.
    pub swap_free_mb: u64,
    /// After the agent exits, stop the processes it started and left running.
    pub cleanup_leftovers: bool,
    /// Regexes on a command line: a leftover matching one is spared.
    pub cleanup_keep: Vec<String>,
    /// When a Claude session falls asleep, ask a small model what it was
    /// about and what is open, for the sleep screen.
    pub summary: bool,
    pub summary_model: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_minutes: 60.0,
            enabled: true,
            exclude_dirs: vec![],
            real_claude: None,
            real_pi: None,
            real_codex: None,
            compact_while_asleep: true,
            sleep_with_draft: true,
            pressure_idle_minutes: 5.0,
            rss_cap_mb: 1500,
            pressure_level: 4,
            swap_free_mb: 512,
            cleanup_leftovers: true,
            cleanup_keep: vec!["claude-mem".into(), "chroma".into()],
            summary: true,
            summary_model: "claude-sonnet-5-5".into(),
        }
    }
}

impl Config {
    /// Read on every check so edits apply to running sessions.
    pub fn load() -> Self {
        let mut cfg: Config = fs::read_to_string(config_path())
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(secs) = std::env::var("ELECTRIC_SHEEP_IDLE_SECS").ok().and_then(|v| v.parse::<f64>().ok()) {
            cfg.idle_minutes = secs / 60.0;
        }
        if std::env::var("ELECTRIC_SHEEP_DISABLE").as_deref() == Ok("1") {
            cfg.enabled = false;
        }
        cfg
    }

    pub fn excludes(&self, cwd: &Path) -> bool {
        self.exclude_dirs.iter().any(|d| {
            let d = d.strip_prefix("~/").map(|rest| home().join(rest)).unwrap_or_else(|| d.into());
            cwd.starts_with(d)
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct HookState {
    pub session_id: Option<String>,
    /// Bumped on every SessionStart, so a resume can tell when claude is up.
    pub session_starts: u64,
    /// When the last prompt was submitted.
    pub last_submit: f64,
    /// A /loop wake-up is due before this time.
    pub wake_until: f64,
    /// Cron job id -> time after which it can no longer fire.
    pub crons: BTreeMap<String, f64>,
    /// Claude's last conversation compaction (PreCompact, PostCompact).
    pub compact_started: f64,
    pub compact_ended: f64,
    /// Directories added with /add-dir, which a resume doesn't restore.
    pub added_dirs: Vec<String>,
}

impl HookState {
    pub fn path(pid: u32) -> PathBuf {
        runtime_dir().join(format!("{pid}.hooks.json"))
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    /// Claude is compacting the conversation, or just finished and is
    /// redrawing it. Seconds after PostCompact that still count.
    pub fn compacting(&self, now: f64) -> bool {
        const SETTLE_SECS: f64 = 10.0;
        self.compact_started > 0.0
            && (self.compact_ended < self.compact_started || now - self.compact_ended < SETTLE_SECS)
    }

    pub fn pending_timers(&self) -> Vec<String> {
        let now = now();
        let mut out = vec![];
        if self.wake_until > now {
            out.push("/loop wake-up".to_string());
        }
        for (id, until) in &self.crons {
            if *until > now {
                out.push(format!("cron {id}"));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Status {
    pub pid: u32,
    /// "claude" or "pi"; empty in files written before pi support (claude).
    pub agent: String,
    pub cwd: String,
    pub session_id: Option<String>,
    pub title: String,
    pub asleep: bool,
    /// When the session last went idle (awake) or went to sleep (asleep).
    pub since: f64,
    /// Why it is being kept awake, if it is idle but not eligible.
    pub held_by: Option<String>,
    /// The last `electric-sheep sleep` request that was refused: (when, why).
    pub refused: Option<(f64, String)>,
    pub child_pid: Option<u32>,
    /// The agent's RSS just before it was stopped, for `status` savings.
    pub freed_kb: u64,
    pub herdr_pane: Option<String>,
    /// The Herdr app terminal the wrapper runs in (`HC_TERMINAL_ID`).
    pub terminal: Option<String>,
    /// Why it went to sleep: "idle", "rss", "pressure" or "forced".
    pub slept_for: Option<String>,
    /// Resuming: the agent is starting and not yet ready for input.
    pub waking: bool,
    /// Asked to exit for sleep, not gone yet; `freed_kb` is already known.
    pub stopping: bool,
}

impl Status {
    pub fn path(pid: u32) -> PathBuf {
        runtime_dir().join(format!("{pid}.json"))
    }

    pub fn save(&self) {
        write_atomic(&Self::path(self.pid), &serde_json::to_vec_pretty(self).unwrap_or_default());
    }

    pub fn load_all() -> Vec<Status> {
        let Ok(entries) = fs::read_dir(runtime_dir()) else { return vec![] };
        let mut out: Vec<Status> = entries
            .flatten()
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".json") && !name.ends_with(".hooks.json")
            })
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .filter_map(|s| serde_json::from_str::<Status>(&s).ok())
            .filter(|s| nix::sys::signal::kill(nix::unistd::Pid::from_raw(s.pid as i32), None).is_ok())
            .collect();
        out.sort_by_key(|s| s.pid);
        out
    }
}

/// Another program's word that a session must stay awake: `<pid>.hold`,
/// written by `electric-sheep hold`. Without `until` it holds for good.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Hold {
    pub until: Option<f64>,
    pub reason: String,
}

impl Hold {
    /// Not `.json`: `status` reads every `<pid>.json` in the runtime dir.
    pub fn path(pid: u32) -> PathBuf {
        runtime_dir().join(format!("{pid}.hold"))
    }

    pub fn set(pid: u32, ttl_secs: Option<f64>, reason: &str) {
        let hold = Hold { until: ttl_secs.map(|t| now() + t), reason: reason.to_string() };
        write_atomic(&Self::path(pid), &serde_json::to_vec(&hold).unwrap_or_default());
    }

    pub fn clear(pid: u32) -> bool {
        fs::remove_file(Self::path(pid)).is_ok()
    }

    /// The hold on `pid`, unless it ran out.
    pub fn active(pid: u32) -> Option<Hold> {
        let hold: Hold = serde_json::from_str(&fs::read_to_string(Self::path(pid)).ok()?).ok()?;
        hold.live(now()).then_some(hold)
    }

    fn live(&self, now: f64) -> bool {
        self.until.is_none_or(|u| u > now)
    }

    pub fn why(&self) -> String {
        if self.reason.is_empty() { "held".into() } else { format!("held: {}", self.reason) }
    }
}

/// One line of the journal: what happened to which session, and when.
pub fn journal_line(event: &str, fields: serde_json::Value, t: f64) -> String {
    let mut line = serde_json::json!({ "t": (t * 1000.0).round() / 1000.0, "event": event });
    if let (Some(line), Some(fields)) = (line.as_object_mut(), fields.as_object()) {
        for (k, v) in fields.iter().filter(|(_, v)| !v.is_null()) {
            line.insert(k.clone(), v.clone());
        }
    }
    line.to_string()
}

/// Append to `journal.jsonl` in the state dir. It outlives the wrapper, so a
/// session id (and its resume command) can be found after a crash or reboot.
pub fn journal(event: &str, fields: serde_json::Value) {
    use std::os::unix::fs::OpenOptionsExt;
    let path = state_dir().join("journal.jsonl");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path) {
        let _ = writeln!(f, "{}", journal_line(event, fields, now()));
    }
}

/// The last time `session_id` went to sleep, as the journal has it: its
/// title, folder and the flags to resume it with.
pub fn last_sleep(session_id: &str) -> Option<serde_json::Value> {
    let text = fs::read_to_string(state_dir().join("journal.jsonl")).ok()?;
    last_sleep_in(&text, session_id)
}

fn last_sleep_in(journal: &str, session_id: &str) -> Option<serde_json::Value> {
    journal.lines().rev()
        .filter(|l| l.contains(session_id))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "sleep" && v["session"] == session_id)
}

/// Where Claude Code keeps a session's conversation, if it has saved one.
pub fn transcript_path(session_id: &str) -> Option<PathBuf> {
    fs::read_dir(claude_dir().join("projects")).ok()?.flatten()
        .map(|d| d.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.exists())
}

/// Claude Code's config directory.
pub fn claude_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude"))
}

/// The permission mode a session was last in. Claude records every change
/// (shift+tab included) but a resume starts in the mode its flags or
/// settings give, so the wrapper carries it over itself.
pub fn last_permission_mode(transcript: &Path, session_id: &str) -> Option<String> {
    use std::io::BufRead;
    const NEEDLE: &[u8] = b"\"type\":\"permission-mode\"";
    let mut mode = None;
    let mut line = vec![];
    let mut r = std::io::BufReader::new(File::open(transcript).ok()?);
    while r.read_until(b'\n', &mut line).ok()? > 0 {
        if line.windows(NEEDLE.len()).any(|w| w == NEEDLE)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line)
            && v["sessionId"] == session_id
            && let Some(m) = v["permissionMode"].as_str()
        {
            mode = Some(m.to_string());
        }
        line.clear();
    }
    mode
}

/// What a running claude process reports about itself in Claude's session
/// registry (`<claude dir>/sessions/<pid>.json`).
pub fn claude_registry(pid: u32) -> Option<serde_json::Value> {
    let s = fs::read_to_string(claude_dir().join(format!("sessions/{pid}.json"))).ok()?;
    serde_json::from_str(&s).ok()
}

/// A live claude process other than `except` has this session open.
pub fn session_open_elsewhere(session_id: &str, except: Option<u32>) -> bool {
    open_sessions(session_id, except).next().is_some()
}

/// The live claude processes, other than `except`, that have this session
/// open, as Claude's registry has them.
fn open_sessions(session_id: &str, except: Option<u32>) -> impl Iterator<Item = serde_json::Value> {
    let id = session_id.to_string();
    fs::read_dir(claude_dir().join("sessions")).into_iter().flatten().flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(move |v| {
            let pid = v["pid"].as_u64().unwrap_or(0) as u32;
            v["sessionId"] == id.as_str() && pid > 0 && Some(pid) != except
                && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
        })
}

/// A person has this session open in another terminal: the pid of that
/// claude. Headless runs (`claude -p`) are not someone's open conversation.
pub fn session_open_interactively(session_id: &str) -> Option<u32> {
    open_sessions(session_id, None)
        .find(|v| v["kind"].as_str().is_none_or(|k| k == "interactive"))
        .and_then(|v| v["pid"].as_u64())
        .map(|p| p as u32)
}

/// What Claude says it is doing, in its registry: "idle", "busy" (a turn,
/// or a background agent, is running), "shell" (background shells are
/// running), "waiting" (on the person). None when it does not say.
pub fn claude_status(pid: u32) -> Option<String> {
    claude_registry(pid)?["status"].as_str().map(String::from)
}

pub fn write_atomic(path: &Path, data: &[u8]) {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if let Ok(mut f) = File::create(&tmp)
        && f.write_all(data).is_ok() {
            let _ = fs::rename(&tmp, path);
            return;
        }
    let _ = fs::remove_file(&tmp);
}

/// Like [`write_atomic`], for what only the user should read (drafts).
pub fn write_private(path: &Path, data: &[u8]) {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if let Ok(mut f) = fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)
        && f.write_all(data).is_ok() {
            let _ = fs::rename(&tmp, path);
            return;
        }
    let _ = fs::remove_file(&tmp);
}

pub fn cleanup(pid: u32) {
    let _ = fs::remove_file(Hold::path(pid));
    let _ = fs::remove_file(Status::path(pid));
    let _ = fs::remove_file(HookState::path(pid));
    let _ = fs::remove_file(HookState::path(pid).with_extension("lock"));
    let _ = fs::remove_file(crate::pi::PiState::path(pid));
    let _ = fs::remove_file(crate::draft::out_path(pid));
    let _ = fs::remove_file(crate::draft::in_path(pid));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_run_out() {
        let forever = Hold { until: None, reason: "pinned".into() };
        assert!(forever.live(1e12));
        assert_eq!(forever.why(), "held: pinned");
        let short = Hold { until: Some(100.0), reason: String::new() };
        assert!(short.live(99.0));
        assert!(!short.live(100.0));
        assert_eq!(short.why(), "held");
    }

    #[test]
    fn journal_lines_are_one_json_object() {
        let line = journal_line("sleep", serde_json::json!({ "pid": 7, "reason": "rss", "session": null }), 12.34567);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "sleep");
        assert_eq!(v["t"], 12.346);
        assert_eq!(v["pid"], 7);
        assert_eq!(v["reason"], "rss");
        assert!(v.get("session").is_none()); // nulls are left out
        assert!(!line.contains('\n'));
    }

    #[test]
    fn finds_the_last_sleep_of_a_session() {
        let journal = [
            journal_line("sleep", serde_json::json!({ "session": "aaa", "title": "first" }), 1.0),
            journal_line("wake", serde_json::json!({ "session": "aaa" }), 2.0),
            journal_line("sleep", serde_json::json!({ "session": "bbb", "title": "other" }), 3.0),
            journal_line("sleep", serde_json::json!({ "session": "aaa", "title": "second" }), 4.0),
            "not json aaa".to_string(),
        ].join("\n");
        assert_eq!(last_sleep_in(&journal, "aaa").unwrap()["title"], "second");
        assert_eq!(last_sleep_in(&journal, "bbb").unwrap()["title"], "other");
        assert!(last_sleep_in(&journal, "ccc").is_none());
    }

    #[test]
    fn new_keys_default_when_missing_from_the_file() {
        let cfg: Config = toml::from_str("idle_minutes = 10\n").unwrap();
        assert_eq!(cfg.idle_minutes, 10.0);
        assert_eq!(cfg.pressure_idle_minutes, 5.0);
        assert_eq!(cfg.rss_cap_mb, 1500);
        assert!(cfg.cleanup_leftovers);
    }
}
