//! Codex (OpenAI's `codex` CLI) support: the same wrapper, with Codex's own
//! session log in place of Claude's hooks and registry.
//!
//! Codex's hooks only run once the person has reviewed and trusted them, so
//! the wrapper does not rely on any. What it knows comes from places anyone
//! can read:
//!
//!   - the screen, classified by herdr's Codex rules (detect.rs): working,
//!     waiting on the person, or idle; and Codex's own line saying commands
//!     it started are still running in background terminals;
//!   - the session's log, `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`,
//!     which Codex keeps open while it runs. Its name gives the session id,
//!     its first line the folder, and `task_started` / `task_complete` /
//!     `turn_aborted` events say whether a turn is running;
//!   - the processes below it.
//!
//! Codex runs with `--no-daemon` under the wrapper (see [`own_server`]).
//!
//! A sleeping session comes back with `codex resume <flags> <id>`, in the
//! folder it ran in.
//!
//! Not known for Codex, so not done: putting an unsent draft back (a draft
//! keeps the session awake instead), and carrying over an approval mode
//! changed inside the session (it wakes with the flags it was started with).

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use serde_json::Value;

/// `codex <command>`s that are not a conversation to hibernate. `resume` and
/// `fork` are: they open one.
const SUBCOMMANDS: &[&str] = &[
    "agents", "exec", "e", "review", "login", "logout", "mcp", "plugin", "app-server", "remote-control",
    "app", "completion", "update", "doctor", "sandbox", "debug", "apply", "a", "queue", "archive",
    "delete", "migrate-rollouts", "migrate-nfs-db", "unarchive", "cloud", "exec-server", "features", "help",
];
const SESSION_COMMANDS: &[&str] = &["resume", "fork"];
/// Options that take a value (`codex --help`).
const VALUE_FLAGS: &[&str] = &[
    "-c", "--config", "--enable", "--disable", "--remote", "--remote-auth-token-env", "-m", "--model",
    "--local-provider", "-p", "--profile", "-s", "--sandbox", "-C", "--cd", "--add-dir", "-a",
    "--ask-for-approval",
];
/// `-i <FILE>...`: every following non-option token is a value.
const VARIADIC_FLAGS: &[&str] = &["-i", "--image"];
/// Not carried to a resume: they pick the session (`resume --last`), belong
/// to the first prompt (`--image`), or would create a new worktree again.
const NOT_RESUMED: &[&str] = &["--last", "--all", "--include-non-interactive", "-i", "--image", "--worktree"];
/// Never a local session to hibernate.
const NOT_WRAPPED: &[&str] = &["-h", "--help", "-V", "--version", "--remote"];

fn name_of(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(n, _)| n)
}

/// The command line, split into the options given (each with its value) and
/// the first word that is neither: a subcommand, or the prompt.
fn parse(args: &[String]) -> (Vec<Vec<String>>, Option<&str>) {
    let (mut options, mut first_word) = (vec![], None);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if a == "--" {
            break;
        }
        if !a.starts_with('-') || a == "-" {
            // The subcommand, a session id or the prompt. Options may follow
            // any of them.
            first_word.get_or_insert(a);
            continue;
        }
        let mut option = vec![a.to_string()];
        let name = name_of(a);
        if VARIADIC_FLAGS.contains(&name) {
            while i < args.len() && !args[i].starts_with('-') {
                option.push(args[i].clone());
                i += 1;
            }
        } else if VALUE_FLAGS.contains(&name) && !a.contains('=') && i < args.len() {
            option.push(args[i].clone());
            i += 1;
        }
        options.push(option);
    }
    (options, first_word)
}

/// Only interactive TTY conversations are wrapped; everything else execs codex.
pub fn wants_wrapping(args: &[String]) -> bool {
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    let (options, first_word) = parse(args);
    // `resume` and `fork` open a conversation; any other first word that is
    // not a subcommand is the prompt.
    debug_assert!(SESSION_COMMANDS.iter().all(|c| !SUBCOMMANDS.contains(c)));
    tty && !first_word.is_some_and(|w| SUBCOMMANDS.contains(&w))
        && !options.iter().any(|o| NOT_WRAPPED.contains(&name_of(&o[0])))
}

/// Options naming a folder. A relative one is meant from where the session
/// was started, and a resume starts in the session's own folder.
const DIR_FLAGS: &[&str] = &["-C", "--cd", "--add-dir"];

/// The options to resume with: the ones the session was started with,
/// without those that only made sense the first time. `codex resume` takes
/// the same options as `codex`. `base`: the folder it was started in, which
/// relative folders are made absolute from.
pub fn resume_args(args: &[String], base: &Path) -> Vec<String> {
    let abs = |dir: &str| base.join(dir).to_string_lossy().into_owned();
    parse(args).0.into_iter()
        .filter(|o| !NOT_RESUMED.contains(&name_of(&o[0])))
        .flat_map(|mut o| {
            if DIR_FLAGS.contains(&name_of(&o[0])) {
                match o[0].split_once('=') {
                    Some((name, dir)) => o[0] = format!("{name}={}", abs(dir)),
                    None => {
                        if let Some(dir) = o.get_mut(1) {
                            *dir = abs(dir);
                        }
                    }
                }
            }
            o
        })
        .collect()
}

/// Codex by default hands the conversation to a background server that
/// every Codex window shares and that outlives them. Putting the window to
/// sleep would free next to nothing, the session log would be open in the
/// server instead of the process the wrapper watches, and the server would
/// look like something the first session left behind. So a wrapped Codex
/// runs its own (`--no-daemon`), as Herdr starts it.
pub fn own_server(mut args: Vec<String>) -> Vec<String> {
    if !parse(&args).0.iter().any(|o| o[0] == "--no-daemon") {
        args.insert(0, "--no-daemon".into());
    }
    args
}

/// Codex's data folder.
pub fn codex_dir() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".codex"))
}

/// The session id in a log's name: `rollout-2026-12-01T10-09-54-<uuid>.jsonl`.
pub fn session_id_of(log: &Path) -> Option<String> {
    let stem = log.file_name()?.to_str()?.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    let uuid_shaped = id.chars().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() });
    uuid_shaped.then(|| id.to_string())
}

/// A session log's path, from text naming open files (`lsof -Fn` output, or
/// one `/proc/<pid>/fd` link).
fn log_in(text: &str) -> Option<PathBuf> {
    text.lines()
        .map(|l| l.strip_prefix('n').unwrap_or(l))
        .find(|l| l.ends_with(".jsonl") && l.rsplit('/').next().is_some_and(|f| f.starts_with("rollout-")))
        .map(PathBuf::from)
        .filter(|p| session_id_of(p).is_some())
}

/// The session log a running codex has open. None before the first prompt:
/// Codex creates it then.
pub fn open_log(pid: u32) -> Option<PathBuf> {
    // Linux: the links are there to read.
    if let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) {
        return fds.flatten().filter_map(|e| fs::read_link(e.path()).ok()).find_map(|p| log_in(&p.to_string_lossy()));
    }
    let out = Command::new("lsof").args(["-a", "-p", &pid.to_string(), "-d", "0-999", "-Fn"]).output().ok()?;
    log_in(&String::from_utf8_lossy(&out.stdout))
}

/// A process other than this one that has the log open: a Codex running
/// this conversation. Codex keeps its session's log open while it runs.
pub fn opened_by(log: &Path) -> Option<u32> {
    let me = std::process::id();
    if Path::new("/proc/self/fd").is_dir() {
        // Linux: every process's open files are there to read.
        return fs::read_dir("/proc").ok()?.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != me)
            .find(|pid| {
                fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten()
                    .any(|fd| fs::read_link(fd.path()).is_ok_and(|p| p == log))
            });
    }
    let out = Command::new("lsof").arg("-t").arg("--").arg(log).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse::<u32>().ok()).find(|pid| *pid != me)
}

/// Codex's own word that commands it started are still running, the line
/// under its last answer: "1 background terminal running · /ps to view".
pub fn says_background(screen: &str) -> bool {
    screen.lines().any(|l| {
        let (n, rest) = l.trim_start().split_once(' ').unwrap_or(("", ""));
        !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && rest.starts_with("background terminal")
    })
}

/// How many processes below `codex` sit on a terminal of their own: Codex
/// gives each background command one. Its MCP servers and helpers share
/// Codex's terminal or have none. `ps`: lines of `pid ppid tty`.
pub fn terminals_below(ps: &str, codex: u32) -> usize {
    let procs: Vec<(u32, u32, &str)> = ps.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?))
        })
        .collect();
    let Some(own) = procs.iter().find(|p| p.0 == codex).map(|p| p.2) else { return 0 };
    let (mut below, mut parents) = (vec![], vec![codex]);
    while let Some(parent) = parents.pop() {
        for p in procs.iter().filter(|p| p.1 == parent && p.0 != codex) {
            if !below.contains(&p.0) {
                below.push(p.0);
                parents.push(p.0);
            }
        }
    }
    procs.iter().filter(|p| below.contains(&p.0) && !matches!(p.2, "?" | "??" | "-") && p.2 != own).count()
}

/// Commands Codex started in background terminals are still running, going
/// by its processes.
pub fn has_background_terminals(codex: u32) -> bool {
    Command::new("ps").args(["-A", "-o", "pid=,ppid=,tty="]).output()
        .is_ok_and(|o| terminals_below(&String::from_utf8_lossy(&o.stdout), codex) > 0)
}

/// A session's log, by its id.
pub fn log_of(session_id: &str) -> Option<PathBuf> {
    if !crate::draft::plain_id(session_id) {
        return None;
    }
    let suffix = format!("-{session_id}.jsonl");
    let dirs = |d: PathBuf| fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    // sessions/<year>/<month>/<day>/rollout-…: newest first, a session
    // resumed today is still in the day it began.
    let years = dirs(codex_dir().join("sessions"));
    let mut logs: Vec<PathBuf> = years.into_iter().flat_map(&dirs).flat_map(&dirs).flat_map(&dirs).collect();
    logs.sort();
    logs.into_iter().rev().find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&suffix)))
}

/// The folder a session runs in, from the first line of its log.
pub fn cwd_of(log: &Path) -> Option<PathBuf> {
    use std::io::BufRead;
    let mut first = String::new();
    std::io::BufReader::new(fs::File::open(log).ok()?).read_line(&mut first).ok()?;
    let v: Value = serde_json::from_str(&first).ok()?;
    (v["type"] == "session_meta").then(|| v["payload"]["cwd"].as_str().map(PathBuf::from)).flatten()
}

/// When the log was last written, in seconds since the epoch.
pub fn written_at(log: &Path) -> Option<f64> {
    let t = fs::metadata(log).ok()?.modified().ok()?;
    t.duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn tail(log: &Path, bytes: u64) -> Option<String> {
    let mut f = fs::File::open(log).ok()?;
    let size = f.metadata().ok()?.len();
    let from = size.saturating_sub(bytes);
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![];
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    Some(if from > 0 { text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default() } else { text })
}

/// A turn is running, as the log's events have it: the last of
/// `task_started`, `task_complete`, `turn_aborted` is a start.
fn turn_running_in(log_text: &str) -> bool {
    log_text.lines().rev()
        .filter(|l| l.contains("\"event_msg\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| match v["payload"]["type"].as_str() {
            Some("task_started") => Some(true),
            Some("task_complete" | "turn_aborted") => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

pub fn turn_running(log: &Path) -> bool {
    tail(log, 512 << 10).is_some_and(|t| turn_running_in(&t))
}

/// What Codex adds around the conversation: its own context blocks.
fn is_context(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<') && t.split_once('>').is_some_and(|(tag, _)| tag[1..].chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// The conversation's end as plain text, in the form summary.rs digests
/// Claude's transcripts into: `PERSON:` / `AGENT:` lines, tool calls and
/// the start of their results.
pub fn digest(log_text: &str) -> String {
    let short = |s: &str, n: usize| -> String {
        let s = s.trim();
        if s.chars().count() <= n { s.to_string() } else { s.chars().take(n.saturating_sub(1)).collect::<String>() + "…" }
    };
    let mut out: Vec<String> = vec![];
    for line in log_text.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        if e["type"] != "response_item" {
            continue;
        }
        let p = &e["payload"];
        match p["type"].as_str() {
            Some("message") => {
                let text = p["content"].as_array().into_iter().flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                match p["role"].as_str() {
                    Some("user") if !text.trim().is_empty() && !is_context(&text) => out.push(format!("PERSON: {}", short(&text, 4000))),
                    Some("assistant") if !text.trim().is_empty() => out.push(format!("AGENT: {}", short(&text, 4000))),
                    _ => {}
                }
            }
            Some("custom_tool_call" | "function_call" | "local_shell_call") => {
                let input = p.get("input").or_else(|| p.get("arguments")).or_else(|| p.get("action")).map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
                out.push(format!("  tool {}: {}", p["name"].as_str().unwrap_or("shell"), short(&input.unwrap_or_default(), 300)));
            }
            Some("custom_tool_call_output" | "function_call_output") => {
                let output = match &p["output"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                out.push(format!("  result: {}", short(&output, 400)));
            }
            _ => {}
        }
    }
    out.join("\n")
}

/// The end of a session's log, digested. `bytes`: how much of it to read.
pub fn digest_of(session_id: &str, bytes: u64) -> Option<String> {
    Some(digest(&tail(&log_of(session_id)?, bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resume_keeps_options_drops_the_rest() {
        let resume_args = |a: &[String]| resume_args(a, Path::new("/started/here"));
        assert_eq!(resume_args(&v(&["-m", "gpt-6", "--no-daemon", "fix the bug"])), v(&["-m", "gpt-6", "--no-daemon"]));
        assert_eq!(resume_args(&v(&["--no-daemon", "resume", "--last"])), v(&["--no-daemon"]));
        assert_eq!(resume_args(&v(&["resume", "01a231b9-dfc0-7993-a3e1-12e79883e5e8", "-s", "read-only"])), v(&["-s", "read-only"]));
        assert_eq!(resume_args(&v(&["-i", "a.png", "b.png", "--search", "look"])), v(&["--search"]));
        assert_eq!(resume_args(&v(&["--model=o3", "--worktree", "-C", "/work"])), v(&["--model=o3", "-C", "/work"]));
        assert_eq!(resume_args(&v(&["-a", "never", "--", "--not-an-option"])), v(&["-a", "never"]));
    }

    #[test]
    fn a_resume_names_folders_from_where_the_session_started() {
        // The resume starts in the session's folder (here /started/here/sub):
        // a relative `-C sub` would be applied a second time.
        let resume_args = |a: &[&str]| resume_args(&v(a), Path::new("/started/here"));
        assert_eq!(resume_args(&["-C", "sub", "--add-dir", "../lib"]), v(&["-C", "/started/here/sub", "--add-dir", "/started/here/../lib"]));
        assert_eq!(resume_args(&["--cd=sub", "--add-dir=/abs"]), v(&["--cd=/started/here/sub", "--add-dir=/abs"]));
    }

    #[test]
    fn a_wrapped_codex_runs_its_own_server() {
        assert_eq!(own_server(v(&["fix the bug"])), v(&["--no-daemon", "fix the bug"]));
        assert_eq!(own_server(v(&["resume", "--no-daemon", "--last"])), v(&["resume", "--no-daemon", "--last"]));
        // The prompt's words are not options.
        assert_eq!(own_server(v(&["--", "--no-daemon"])), v(&["--no-daemon", "--", "--no-daemon"]));
    }

    #[test]
    fn sees_background_terminals() {
        let screen = "• started\n\n  Worked for 7s • 12:00\n\n  1 background terminal running · /ps to view · /stop to close\n\n› Ask Codex to do anything\n";
        assert!(says_background(screen));
        assert!(says_background("  3 background terminals running · /ps to view"));
        assert!(!says_background("• I ran it in a background terminal.\n› Ask Codex to do anything\n"));
        // codex (10) on ttys052: an MCP server on the same terminal, a helper
        // with none, a background command on its own, and a stranger's.
        let ps = "10 9 ttys052\n11 10 ttys052\n12 10 ??\n13 10 ttys054\n14 13 ttys054\n20 1 ttys060\n";
        assert_eq!(terminals_below(ps, 10), 2);
        assert_eq!(terminals_below("10 9 ttys052\n11 10 ttys052\n12 10 ??\n", 10), 0);
        assert_eq!(terminals_below(ps, 99), 0);
    }

    #[test]
    fn tells_a_conversation_from_a_command() {
        let word = |a: &[&str]| parse(&v(a)).1.map(String::from);
        assert_eq!(word(&["-m", "exec", "fix it"]), Some("fix it".into())); // `exec` is -m's value
        assert_eq!(word(&["exec", "fix it"]), Some("exec".into()));
        assert_eq!(word(&["--no-daemon"]), None);
        assert_eq!(word(&["resume", "--last"]), Some("resume".into()));
    }

    #[test]
    fn reads_the_session_id_from_a_log_name() {
        let log = Path::new("/h/.codex/sessions/2026/12/01/rollout-2026-12-01T10-09-54-01a231b9-dfc0-7993-a3e1-12e79883e5e8.jsonl");
        assert_eq!(session_id_of(log).as_deref(), Some("01a231b9-dfc0-7993-a3e1-12e79883e5e8"));
        assert_eq!(session_id_of(Path::new("/x/rollout-short.jsonl")), None);
        assert_eq!(session_id_of(Path::new("/x/other-01a231b9-dfc0-7993-a3e1-12e79883e5e8.jsonl")), None);
    }

    #[test]
    fn finds_the_open_log_among_open_files() {
        let lsof = "p87497\nf0\nn/dev/ttys012\nf12\nn/Users/x/.codex/sqlite/goals_1.sqlite\nf17\nn/Users/x/.codex/sessions/2026/12/01/rollout-2026-12-01T10-09-54-01a231b9-dfc0-7993-a3e1-12e79883e5e8.jsonl\n";
        assert_eq!(log_in(lsof).and_then(|p| session_id_of(&p)).as_deref(), Some("01a231b9-dfc0-7993-a3e1-12e79883e5e8"));
        assert_eq!(log_in("p1\nn/dev/null\nn/x/notes.jsonl\n"), None);
    }

    #[test]
    fn knows_when_a_turn_is_running() {
        let ev = |t: &str| format!(r#"{{"type":"event_msg","payload":{{"type":"{t}"}}}}"#);
        let log = |events: &[&str]| events.iter().map(|t| ev(t)).collect::<Vec<_>>().join("\n");
        assert!(turn_running_in(&log(&["task_started", "item_completed", "token_count"])));
        assert!(!turn_running_in(&log(&["task_started", "token_count", "task_complete"])));
        assert!(!turn_running_in(&log(&["task_started", "turn_aborted"])));
        assert!(turn_running_in(&log(&["task_complete", "thread_settings_applied", "task_started"])));
        assert!(!turn_running_in(""));
    }

    #[test]
    fn digests_a_session_log() {
        let t = [
            r#"{"type":"session_meta","payload":{"id":"x","cwd":"/work"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are Codex"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/work</cwd>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fix the flaky test"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[]}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"cargo test"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","output":"1 failed"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"One test fails."}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#,
        ]
        .join("\n");
        assert_eq!(digest(&t), "PERSON: Fix the flaky test\n  tool exec: cargo test\n  result: 1 failed\nAGENT: One test fails.");
    }
}
