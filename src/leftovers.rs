//! Processes Claude started and left behind.
//!
//! When Claude exits, an MCP server, a headless browser or a sub-agent can
//! stay running with no parent, holding 40–600 MB each. The wrapper notes
//! what was below Claude while it ran; once Claude is gone, whatever of that
//! is still alive is asked to exit, then killed.
//!
//! Only processes seen in this Claude's own tree are ever touched, each
//! known by pid and start time, so a pid number used again is another
//! process and is left alone. Nothing is matched by name, except to spare
//! it (`cleanup_keep`).
//!
//! The sweep takes a few seconds and the wrapper may be exiting, so a
//! detached `electric-sheep __sweep <file>` does it.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::memory::{self, Proc};
use crate::state::{runtime_dir, write_atomic};

/// Claude's own shutdown gets this long to take its children with it.
const SETTLE: Duration = Duration::from_secs(2);
/// A leftover asked to exit has this long before it is killed.
const GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub pid: u32,
    pub started: String,
    pub args: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Job {
    seen: Vec<Seen>,
    keep: Vec<String>,
    wrapper: u32,
    session_id: Option<String>,
}

/// What is below `claude` right now.
pub fn below(procs: &[Proc], claude: u32) -> Vec<Seen> {
    memory::descendants(procs, claude)
        .into_iter()
        .map(|p| Seen { pid: p.pid, started: p.started.clone(), args: p.args.clone() })
        .collect()
}

/// Those of `seen` still running (same pid, same start time) and not spared.
pub fn survivors<'a>(seen: &'a [Seen], procs: &[Proc], keep: &[Regex]) -> Vec<&'a Seen> {
    seen.iter()
        .filter(|s| s.pid > 1 && s.pid != std::process::id())
        .filter(|s| procs.iter().any(|p| p.pid == s.pid && p.started == s.started))
        .filter(|s| !keep.iter().any(|re| re.is_match(&s.args)))
        .collect()
}

/// Not `.json`: `status` reads every `<pid>.json` in the runtime dir.
/// One file per sweep: a session that sleeps, wakes and exits within
/// seconds starts two.
fn job_path(wrapper: u32) -> PathBuf {
    runtime_dir().join(format!("{wrapper}.{:.0}.leftovers", crate::state::now() * 1000.0))
}

/// Start the sweep of `seen` in the background. The caller keeps the child
/// only to reap it; it finishes on its own.
pub fn sweep_later(exe: &str, wrapper: u32, session_id: Option<&str>, seen: &[Seen], keep: &[String]) -> Option<Child> {
    if seen.is_empty() {
        return None;
    }
    let path = job_path(wrapper);
    let job = Job { seen: seen.to_vec(), keep: keep.to_vec(), wrapper, session_id: session_id.map(String::from) };
    write_atomic(&path, &serde_json::to_vec(&job).ok()?);
    let mut cmd = Command::new(exe);
    cmd.arg("__sweep").arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        // Its own session: a closing terminal's SIGHUP must not stop it.
        cmd.pre_exec(|| {
            nix::unistd::setsid()?;
            Ok(())
        });
    }
    let child = crate::retry::spawn_now(&mut cmd).ok();
    if child.is_none() {
        let _ = std::fs::remove_file(&path);
    }
    child
}

/// The `cleanup_keep` patterns, compiled. All of them or none: with one
/// that is not a regex left out, the process it was written to spare would
/// be stopped.
pub fn patterns(keep: &[String]) -> Result<Vec<Regex>, String> {
    keep.iter()
        .map(|k| Regex::new(k).map_err(|_| format!("cleanup_keep: `{k}` is not a regex")))
        .collect()
}

/// `electric-sheep __sweep <file>`.
pub fn run(path: &Path) -> i32 {
    let job = std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<Job>(&s).ok());
    let _ = std::fs::remove_file(path);
    let Some(job) = job else { return 1 };
    let keep = match patterns(&job.keep) {
        Ok(keep) => keep,
        Err(why) => {
            crate::state::journal("leftovers", serde_json::json!({ "pid": job.wrapper, "session": job.session_id, "skipped": why }));
            return 1;
        }
    };
    std::thread::sleep(SETTLE);
    let asked: Vec<Seen> = survivors(&job.seen, &memory::table(), &keep).into_iter().cloned().collect();
    if asked.is_empty() {
        return 0;
    }
    for s in &asked {
        let _ = kill(Pid::from_raw(s.pid as i32), Signal::SIGTERM);
    }
    std::thread::sleep(GRACE);
    let killed: Vec<u32> = survivors(&asked, &memory::table(), &keep).into_iter().map(|s| s.pid).collect();
    for pid in &killed {
        let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGKILL);
    }
    crate::state::journal("leftovers", serde_json::json!({
        "pid": job.wrapper,
        "session": job.session_id,
        "stopped": asked.iter().map(|s| serde_json::json!({
            "pid": s.pid,
            "command": s.args.chars().take(120).collect::<String>(),
            "killed": killed.contains(&s.pid),
        })).collect::<Vec<_>>(),
    }));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_patterns_compile_all_or_none() {
        assert_eq!(patterns(&["claude-mem".into(), "^uv run".into()]).map(|p| p.len()), Ok(2));
        let bad = patterns(&["claude-mem".into(), "my(server".into()]);
        assert!(bad.is_err_and(|e| e.contains("my(server")));
    }

    fn proc_(pid: u32, ppid: u32, started: &str, args: &str) -> Proc {
        Proc { pid, ppid, rss_kb: 1, started: started.into(), args: args.into() }
    }

    #[test]
    fn only_what_was_below_claude_and_is_still_the_same_process() {
        let before = vec![
            proc_(900_001, 1, "t0", "claude"),
            proc_(900_002, 900_001, "t1", "node mcp-server.js"),
            proc_(900_003, 900_001, "t2", "uv run claude-mem worker --daemon"),
            proc_(900_004, 900_002, "t3", "chrome --headless"),
            proc_(900_009, 1, "t4", "node someone-elses-server.js"),
        ];
        let seen = below(&before, 900_001);
        assert_eq!(seen.len(), 3);

        // Claude is gone; its children now belong to pid 1. 900_004 exited
        // and its number went to a new process.
        let after = vec![
            proc_(900_002, 1, "t1", "node mcp-server.js"),
            proc_(900_003, 1, "t2", "uv run claude-mem worker --daemon"),
            proc_(900_004, 1, "t9", "vim notes.txt"),
            proc_(900_009, 1, "t4", "node someone-elses-server.js"),
        ];
        let keep = vec![Regex::new("claude-mem").unwrap()];
        let left: Vec<u32> = survivors(&seen, &after, &keep).iter().map(|s| s.pid).collect();
        assert_eq!(left, vec![900_002]);
        // Without the spare list, the daemon goes too; the reused pid never does.
        let left: Vec<u32> = survivors(&seen, &after, &[]).iter().map(|s| s.pid).collect();
        assert_eq!(left, vec![900_002, 900_003]);
    }

    #[test]
    fn never_pid_one_or_itself() {
        let me = std::process::id();
        let seen = vec![
            Seen { pid: 1, started: "t".into(), args: "launchd".into() },
            Seen { pid: me, started: "t".into(), args: "self".into() },
        ];
        let procs = vec![proc_(1, 0, "t", "launchd"), proc_(me, 1, "t", "self")];
        assert!(survivors(&seen, &procs, &[]).is_empty());
    }
}
