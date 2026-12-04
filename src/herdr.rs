//! Optional integration with herdr (https://herdr.dev), active when the
//! wrapper runs inside a herdr pane. Herdr already recognizes the wrapper as a
//! `claude` (or `codex`) agent because it is invoked through a symlink of that
//! name; this only adds a sidebar label while the session sleeps.

use std::process::{Command, Stdio};

pub fn pane() -> Option<String> {
    if std::env::var("HERDR_ENV").as_deref() != Ok("1") || nested().is_some() {
        return None;
    }
    std::env::var("HERDR_PANE_ID").ok()
}

fn herdr(args: &[&str]) {
    let _ = Command::new("herdr").args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// A toast in herdr, for results of plugin actions (which have no terminal).
pub fn notify(title: &str, body: &str) {
    if std::env::var_os("HERDR_PLUGIN_ID").is_none() {
        return;
    }
    let bin = std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".into());
    let _ = Command::new(bin).args(["notification", "show", title, "--body", body])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// The Herdr app terminal this runs in, if any. `HC_TERMINAL_ID` (like
/// `HERDR_PANE_ID`) is inherited by everything started below that terminal,
/// including a wrapper an agent runs itself (testing electric-sheep, say):
/// that one would label the outer terminal, and its labels outlive it. So a
/// nested wrapper (see `nested`) is not that terminal's.
pub fn terminal() -> Option<String> {
    std::env::var("HC_TERMINAL_ID").ok().filter(|t| !t.is_empty() && nested().is_none())
}

/// Why this wrapper runs inside another agent, if it does: then the Herdr
/// terminal or pane it inherited belongs to that agent, not to it.
/// - `ELECTRIC_SHEEP_PID`, which every wrapper exports to its agent's whole
///   subtree, names a live wrapper. This survives what parentage does not: a
///   detached tmux session, a background job reparented to launchd.
/// - Failing that, an agent (or wrapper) is among its ancestors: an agent
///   run without the wrapper. tmux or ssh between the terminal and the
///   wrapper don't count; tmux between an agent and the wrapper is what the
///   variable is for.
///
/// Not covered: a tmux server started outside any agent, whose panes carry
/// its environment, not the agent's that asked for the pane.
pub fn nested() -> Option<String> {
    static N: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    N.get_or_init(|| {
        if std::env::var_os("HC_TERMINAL_ID").is_none() && std::env::var_os("HERDR_PANE_ID").is_none() {
            return None;
        }
        let why = wrapper_above().or_else(agent_above)?;
        crate::session::log(&format!("{why} runs above this wrapper: not labelling its Herdr terminal or pane"));
        Some(why)
    })
    .clone()
}

/// The live wrapper `ELECTRIC_SHEEP_PID` names. A pid alone could have been
/// reused since; a wrapper's status file says it is still one.
fn wrapper_above() -> Option<String> {
    let pid: u32 = std::env::var("ELECTRIC_SHEEP_PID").ok()?.parse().ok()?;
    let live = pid != std::process::id()
        && crate::state::Status::path(pid).exists()
        && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok();
    live.then(|| format!("electric-sheep (pid {pid})"))
}

/// The programs an agent above this process would be.
const AGENTS: &[&str] = &["claude", "codex", "electric-sheep"];

/// The first ancestor that is an agent (or another wrapper), if any.
fn agent_above() -> Option<String> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,ppid=,comm="]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    first_agent(std::os::unix::process::parent_id(), &ps_table(&String::from_utf8_lossy(&out.stdout)))
}

/// `ps -o pid=,ppid=,comm=` by pid. On macOS `comm` is the whole program
/// path, spaces included, so it is the rest of the line.
fn ps_table(out: &str) -> std::collections::HashMap<u32, (u32, String)> {
    out.lines()
        .filter_map(|l| {
            let (pid, rest) = l.trim_start().split_once(char::is_whitespace)?;
            let (ppid, comm) = rest.trim_start().split_once(char::is_whitespace).unwrap_or((rest.trim(), ""));
            Some((pid.parse().ok()?, (ppid.parse().ok()?, comm.trim().to_string())))
        })
        .collect()
}

fn first_agent(mut pid: u32, procs: &std::collections::HashMap<u32, (u32, String)>) -> Option<String> {
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        let (ppid, comm) = procs.get(&pid)?;
        let name = comm.rsplit('/').next().unwrap_or(comm).trim_start_matches('-');
        if AGENTS.contains(&name) {
            return Some(format!("{name} (pid {pid})"));
        }
        pid = *ppid;
    }
    None
}

/// Where a wrapper that hung up while asleep notes that it left its labels
/// on `terminal` on purpose: they are how the terminal, when it comes back,
/// restores that session (`asleep <id>`), not leftovers.
fn kept_path(terminal: &str) -> std::path::PathBuf {
    crate::state::state_dir().join("kept").join(terminal.replace('/', "_"))
}

/// The labels were left on purpose (see `kept_path`).
pub fn keep_labels() {
    if let Some(t) = terminal() {
        let p = kept_path(&t);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, b"");
    }
}

/// Labels this terminal is no longer kept for: the session they pointed at
/// is back, or awake.
fn unkeep_labels() {
    if let Some(t) = terminal() {
        let _ = std::fs::remove_file(kept_path(&t));
    }
}

/// A new wrapper in this terminal. A wrapper killed outright never clears
/// its labels, so the Sleeping list would keep showing a session nobody
/// holds. Left alone: labels another live wrapper here (a tmux pane) may
/// own, and labels a wrapper kept on purpose when it hung up (`keep_labels`).
pub fn clear_stale(agent: &str) {
    let Some(t) = terminal() else { return };
    let me = std::process::id();
    if kept_path(&t).exists() {
        return;
    }
    if crate::state::Status::load_all().iter().any(|s| s.pid != me && s.terminal.as_deref() == Some(t.as_str())) {
        return;
    }
    let mut labels = awake_labels();
    labels.extend(["claude.pid=".to_string(), "claude.session=".to_string()]);
    hc_labels(&labels);
    clear_pane(agent);
}

/// What `mark_awake` and `clear_stale` remove.
fn awake_labels() -> Vec<String> {
    let mut labels = vec!["hibernated=".to_string()];
    labels.extend(SLEEP_LABELS.iter().map(|k| format!("{k}=")));
    labels
}

fn clear_pane(agent: &str) {
    if let Some(p) = pane() {
        herdr(&["pane", "report-metadata", &p, "--source", "electric-sheep", "--agent", agent, "--clear-state-labels"]);
    }
}

/// herdr-core (`hc`, used by the Herdr app): labels on the terminal, which
/// the app's mods read. `key=` removes one.
fn hc_labels(labels: &[String]) {
    let Some(t) = terminal() else { return };
    let done = Command::new("hc").arg("label").arg(&t).args(labels)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output();
    match done {
        Ok(o) if o.status.success() => {}
        Ok(o) => crate::session::log(&format!("hc label {labels:?}: {} {}", o.status, String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => crate::session::log(&format!("hc label {labels:?}: {e}")),
    }
}

/// The Herdr app's Sleeping list (its `agent-sleep` mod and sidebar) reads
/// these off the terminal: `agent-sleep` holds the session id while the
/// session sleeps. The last four are from the mod's own, older engine and
/// are only ever cleared here.
const SLEEP_LABELS: &[&str] = &[
    "agent-sleep", "agent-sleep.agent", "agent-sleep.title", "agent-sleep.since", "agent-sleep.unseen",
    "agent-sleep.state", "agent-sleep.at", "agent-sleep.cwd",
    "agent-sleep.prompt", "agent-sleep.waker", "agent-sleep.flags", "agent-sleep.stub",
];

/// A label value: one line, not too long.
fn label_text(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(120).collect::<String>().trim().to_string()
}

/// What the Sleeping list shows for a sleeping Claude session.
pub struct Asleep<'a> {
    /// "claude" or "codex".
    pub agent: &'a str,
    pub session_id: &'a str,
    pub title: &'a str,
    pub cwd: &'a str,
    /// It had finished and nobody had looked at the result yet.
    pub unseen: bool,
    /// When it fell asleep, in seconds since the epoch.
    pub since: f64,
}

fn asleep_labels(a: &Asleep) -> Vec<String> {
    vec![
        "hibernated=1".to_string(),
        format!("agent-sleep={}", label_text(a.session_id)),
        format!("agent-sleep.agent={}", label_text(a.agent)),
        format!("agent-sleep.title={}", label_text(a.title)),
        format!("agent-sleep.since={}", (a.since * 1000.0) as u64),
        format!("agent-sleep.unseen={}", if a.unseen { "1" } else { "" }),
        "agent-sleep.state=".to_string(),
        "agent-sleep.at=".to_string(),
        format!("agent-sleep.cwd={}", label_text(a.cwd)),
    ]
}

fn now_ms() -> u64 {
    (crate::state::now() * 1000.0) as u64
}

/// The terminal's foreground process is the wrapper, not Claude, so Claude's
/// own session file (`sessions/<pid>.json`) cannot be found from it. These
/// labels say which Claude runs here, and which conversation it is; the
/// conversation stays labelled while it sleeps.
pub fn label_session(claude_pid: Option<u32>, session_id: Option<&str>) {
    hc_labels(&[
        format!("claude.pid={}", claude_pid.map(|p| p.to_string()).unwrap_or_default()),
        format!("claude.session={}", session_id.unwrap_or_default()),
    ]);
}

/// `asleep`: for a Claude session, what the Sleeping list shows; other
/// agents only get the `hibernated` label.
pub fn mark_asleep(agent: &str, asleep: Option<&Asleep>) {
    match asleep {
        Some(a) => hc_labels(&asleep_labels(a)),
        None => hc_labels(&["hibernated=1".to_string()]),
    }
    // A live wrapper holds them now (a restore, say): no longer kept.
    unkeep_labels();
    if let Some(p) = pane() {
        herdr(&["pane", "report-metadata", &p, "--source", "electric-sheep", "--agent", agent, "--state-label", "idle=💤 hibernated"]);
    }
}

/// The session is being resumed: the Sleeping list shows it as waking.
pub fn mark_waking() {
    hc_labels(&["agent-sleep.state=waking".to_string(), format!("agent-sleep.at={}", now_ms())]);
}

/// A resume that failed: asleep again.
pub fn mark_still_asleep() {
    hc_labels(&["agent-sleep.state=".to_string(), "agent-sleep.at=".to_string()]);
}

pub fn mark_awake(agent: &str) {
    hc_labels(&awake_labels());
    clear_pane(agent);
    unkeep_labels();
}

/// The state in a status report a program printed for Herdr (OSC 7501:
/// `ESC ] 7501 ; state=done:app=claude-code BEL`), if `data` holds one.
/// The last one wins.
pub fn reported_state(data: &[u8]) -> Option<String> {
    const INTRO: &[u8] = b"\x1b]7501;state=";
    let at = data.windows(INTRO.len()).rposition(|w| w == INTRO)?;
    let rest = &data[at + INTRO.len()..];
    let end = rest.iter().position(|b| matches!(b, b':' | 0x07 | 0x1b))?;
    let word = std::str::from_utf8(&rest[..end]).ok()?;
    (!word.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic())).then(|| word.to_string())
}

/// What to print so Herdr shows the terminal as idle: a sleeping session
/// must not stay "working" or "done" in its tab for as long as it sleeps.
/// `app`: the name the agent itself reports under.
pub fn report_idle(app: &str) -> Vec<u8> {
    format!("\x1b]7501;state=idle:app={app}\x07").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrapper_below_an_agent_is_not_the_terminals() {
        let p = |v: &[(u32, u32, &str)]| v.iter().map(|&(a, b, c)| (a, (b, c.to_string()))).collect::<std::collections::HashMap<_, _>>();
        // zsh (terminal) → tmux client → bash: no agent above.
        assert_eq!(first_agent(30, &p(&[(10, 1, "-zsh"), (20, 10, "tmux"), (30, 20, "bash")])), None);
        // zsh → claude shim (wrapper) → pty leader → claude → bash → test wrapper.
        let nested = p(&[(10, 1, "-zsh"), (20, 10, "/Users/x/.local/bin/claude"), (25, 20, "electric-sheep"), (30, 25, "codex"), (40, 30, "/bin/bash")]);
        assert_eq!(first_agent(40, &nested).as_deref(), Some("codex (pid 30)"));
        // A tmux server's pane: its parent is the server, under launchd. The
        // walk can't see the agent; `ELECTRIC_SHEEP_PID` is what catches it.
        assert_eq!(first_agent(40, &p(&[(30, 1, "tmux"), (40, 30, "bash")])), None);
        // A pid that is gone ends the walk.
        assert_eq!(first_agent(40, &p(&[(40, 35, "bash")])), None);
    }

    #[test]
    fn reads_program_paths_with_spaces() {
        let t = ps_table("  101     1 /Applications/Herdr Core.app/Contents/MacOS/herdr\n  202   101 /x/claude stuff/bin/foo\n  303   202 claude\n");
        assert_eq!(t[&101], (1, "/Applications/Herdr Core.app/Contents/MacOS/herdr".to_string()));
        assert_eq!(first_agent(202, &t), None);
        assert_eq!(first_agent(303, &t).as_deref(), Some("claude (pid 303)"));
    }

    #[test]
    fn reads_the_last_reported_state() {
        assert_eq!(reported_state(b"\x1b]7501;state=done:app=claude-code\x07").as_deref(), Some("done"));
        assert_eq!(reported_state(b"x\x1b]7501;state=working:app=claude-code\x07y\x1b]7501;state=idle:app=claude-code\x07").as_deref(), Some("idle"));
        assert_eq!(reported_state(b"\x1b]7501;state=blocked\x1b\\").as_deref(), Some("blocked"));
        assert_eq!(reported_state(b"\x1b]7501;?\x07"), None);
        assert_eq!(reported_state(b"\x1b]7501;state=wor"), None); // cut off: wait for the next one
        assert_eq!(reported_state(b"plain text"), None);
    }

    #[test]
    fn labels_a_sleeping_session_for_the_sleeping_list() {
        let a = Asleep { agent: "claude", session_id: "36c15390-577f", title: "Fix the\nflaky test", cwd: "/work/app", unseen: true, since: 1.234 };
        let labels = asleep_labels(&a);
        assert!(labels.contains(&"agent-sleep=36c15390-577f".to_string()));
        assert!(labels.contains(&"agent-sleep.title=Fix the flaky test".to_string()));
        assert!(labels.contains(&"agent-sleep.since=1234".to_string()));
        assert!(labels.contains(&"agent-sleep.unseen=1".to_string()));
        assert!(labels.contains(&"agent-sleep.state=".to_string()));
        // Everything set is also something mark_awake clears.
        for l in &labels {
            let key = l.split('=').next().unwrap();
            assert!(key == "hibernated" || SLEEP_LABELS.contains(&key), "{key}");
        }
    }
}
