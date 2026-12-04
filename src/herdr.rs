//! Optional integration with herdr (https://herdr.dev), active when the
//! wrapper runs inside a herdr pane. Herdr already recognizes the wrapper as a
//! `claude` (or `codex`) agent because it is invoked through a symlink of that
//! name; this only adds a sidebar label while the session sleeps.

use std::process::{Command, Stdio};

pub fn pane() -> Option<String> {
    (std::env::var("HERDR_ENV").as_deref() == Ok("1")).then(|| std::env::var("HERDR_PANE_ID").ok()).flatten()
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

/// The Herdr app terminal this runs in, if any. `HC_TERMINAL_ID` is
/// inherited by everything started below that terminal, including a wrapper
/// an agent runs itself (testing electric-sheep, say): that one would label
/// the outer terminal, and its labels outlive it. So a wrapper with another
/// agent above it is not that terminal's. tmux, ssh and the like are fine:
/// only an agent in between counts.
pub fn terminal() -> Option<String> {
    static T: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let t = std::env::var("HC_TERMINAL_ID").ok().filter(|t| !t.is_empty())?;
        if let Some(above) = agent_above() {
            crate::session::log(&format!("{above} runs above this wrapper: not labelling terminal {t}"));
            return None;
        }
        Some(t)
    })
    .clone()
}

/// The programs an agent above this process would be.
const AGENTS: &[&str] = &["claude", "codex", "electric-sheep"];

/// The first ancestor that is an agent (or another wrapper), if any.
fn agent_above() -> Option<String> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,ppid=,args="]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let table = String::from_utf8_lossy(&out.stdout);
    let procs: std::collections::HashMap<u32, (u32, String)> = table
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let ppid = w.next()?.parse().ok()?;
            Some((pid, (ppid, w.next().unwrap_or_default().to_string())))
        })
        .collect();
    first_agent(std::os::unix::process::parent_id(), &procs)
}

fn first_agent(mut pid: u32, procs: &std::collections::HashMap<u32, (u32, String)>) -> Option<String> {
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        let (ppid, argv0) = procs.get(&pid)?;
        let name = argv0.rsplit('/').next().unwrap_or(argv0).trim_start_matches('-');
        if AGENTS.contains(&name) {
            return Some(format!("{name} (pid {pid})"));
        }
        pid = *ppid;
    }
    None
}

/// A new wrapper in this terminal: whatever slept here before is gone (a
/// wrapper killed outright never clears its labels), so the Sleeping list
/// must not show it.
pub fn clear_stale() {
    let mut labels = vec!["hibernated=".to_string()];
    labels.extend(SLEEP_LABELS.iter().map(|k| format!("{k}=")));
    hc_labels(&labels);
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
    let mut labels = vec!["hibernated=".to_string()];
    labels.extend(SLEEP_LABELS.iter().map(|k| format!("{k}=")));
    hc_labels(&labels);
    if let Some(p) = pane() {
        herdr(&["pane", "report-metadata", &p, "--source", "electric-sheep", "--agent", agent, "--clear-state-labels"]);
    }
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
    #[test]
    fn a_wrapper_below_an_agent_is_not_the_terminals() {
        use std::collections::HashMap;
        let p = |v: &[(u32, u32, &str)]| v.iter().map(|&(a, b, c)| (a, (b, c.to_string()))).collect::<HashMap<_, _>>();
        // zsh (terminal) → tmux client → bash: no agent above.
        assert_eq!(super::first_agent(30, &p(&[(10, 1, "-zsh"), (20, 10, "tmux"), (30, 20, "bash")])), None);
        // zsh → claude shim (wrapper) → claude → bash → test wrapper.
        let nested = p(&[(10, 1, "-zsh"), (20, 10, "/Users/x/.local/bin/claude"), (30, 20, "claude"), (40, 30, "/bin/bash")]);
        assert_eq!(super::first_agent(40, &nested).as_deref(), Some("claude (pid 30)"));
    }

    use super::*;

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
