//! The wrapper: runs claude on a PTY we own, proxies the terminal, and swaps
//! claude for a ~2 MB sleep screen when the session has been idle long enough.
//!
//!   awake ──idle + guards pass──▶ SIGTERM claude ──exit──▶ asleep
//!     ▲                                                     │
//!     └── ready (SessionStart + quiet) ◀── waking ◀── input or SIGUSR2
//!
//! Input that wakes the session is held and written to claude once it is
//! ready, so nothing typed during the resume is lost.
//!
//! Codex runs under the same wrapper: its state comes from its screen and
//! its session log (codex.rs), and it resumes with `codex resume <id>`.
//!
//! pi runs under the same wrapper. Its state comes from the extension in
//! pi.rs instead of Claude's hooks and screen rules, and it resumes with
//! `pi --session <file>`.

use std::hash::{Hash, Hasher};
use std::num::NonZeroU16;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::termios::{self, SetArg, Termios};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::state::{Config, Hold, HookState, Status, journal, now};
use crate::pi::{self, PiState};
use crate::{args, codex, compact, detect, draft, herdr, hook, leftovers, memory, summary};

nix::ioctl_read_bad!(get_winsize, libc::TIOCGWINSZ, Winsize);
nix::ioctl_write_ptr_bad!(set_winsize, libc::TIOCSWINSZ, Winsize);

const TICK: Duration = Duration::from_millis(1000);
/// How often to check whether a resuming claude is ready.
const WAKE_POLL: Duration = Duration::from_millis(50);
/// Output must be quiet this long after SessionStart before replaying input.
const READY_QUIET: Duration = Duration::from_millis(300);
/// Show claude even though it isn't ready yet, in case it is waiting on a
/// dialog the detection rules don't know.
const REVEAL_AFTER: Duration = Duration::from_secs(8);
/// Give up on replaying held input if claude isn't ready by then.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Screen changes closer together than this are one burst of activity.
const BURST_GAP: Duration = Duration::from_secs(5);
const KILL_GRACE: Duration = Duration::from_secs(15);
/// How often the agent's process tree is read, and the memory check redone.
const SAMPLE_EVERY: Duration = Duration::from_secs(30);
/// How long a resumed agent has to put the draft back before it is pasted.
const DRAFT_WAIT: Duration = Duration::from_secs(8);
/// Turn off the terminal modes claude may have left on: kitty keyboard,
/// bracketed paste, mouse and focus reporting, alternate screen; show the cursor.
const RESET_MODES: &str = "\x1b[<u\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?1049l\x1b[?25h\x1b[0m";

/// Input the terminal generates on its own: focus in and out. It must not
/// count as a keystroke (or the session wakes when its pane is focused).
fn without_terminal_reports(data: &[u8]) -> Vec<u8> {
    // Replies the terminal sends on its own are not keypresses: focus in/out,
    // light/dark reports (CSI ? 997 ; n n), other CSI ? / CSI > replies
    // (DSR, DA, DECRQM, kitty keyboard flags), and OSC/DCS/APC strings
    // (color queries, XTVERSION). A theme change must not wake every session.
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O") {
            i += 3;
        } else if rest.len() > 2 && rest[0] == 0x1b && rest[1] == b'[' && (rest[2] == b'?' || rest[2] == b'>') {
            let end = rest[3..].iter().position(|b| (0x40..=0x7e).contains(b));
            i += end.map_or(rest.len(), |e| 3 + e + 1);
        } else if rest.len() > 1 && rest[0] == 0x1b && matches!(rest[1], b']' | b'P' | b'_') {
            let mut j = 2;
            while j < rest.len() && rest[j] != 0x07 && !rest[j..].starts_with(b"\x1b\\") {
                j += 1;
            }
            i += if j >= rest.len() { j } else if rest[j] == 0x07 { j + 1 } else { j + 2 };
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod report_tests {
    use super::without_terminal_reports as f;
    #[test]
    fn drops_reports_keeps_keys() {
        assert!(f(b"\x1b[?997;1n").is_empty());
        assert!(f(b"\x1b[?997;2n\x1b[I").is_empty());
        assert!(f(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\").is_empty());
        assert!(f(b"\x1b]10;rgb:5858/6e6e/7575\x07").is_empty());
        assert!(f(b"\x1b[?1;2c\x1b[>1;10;0c").is_empty());
        assert_eq!(f(b"\x1b[?997;1na"), b"a");
        assert_eq!(f(b"\x1b[A"), b"\x1b[A");
        assert_eq!(f(b"\r"), b"\r");
        assert_eq!(f(b"\x1b"), b"\x1b");
    }
}

/// Keeps the window title claude sets (OSC 0/2); vt100 reports it by callback.
#[derive(Default)]
struct TitleCb {
    title: String,
}

impl vt100::Callbacks for TitleCb {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn new_parser(ws: &Winsize) -> vt100::Parser<TitleCb> {
    vt100::Parser::new_with_callbacks(nz(ws.ws_row), nz(ws.ws_col), 0, TitleCb::default())
}

/// The program the wrapper runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Pi,
    Codex,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Pi => "pi",
            Agent::Codex => "codex",
        }
    }
}

struct Signals {
    winch: Arc<AtomicBool>,
    chld: Arc<AtomicBool>,
    term: Arc<AtomicBool>,
    hup: Arc<AtomicBool>,
    sleep_now: Arc<AtomicBool>,
    wake_now: Arc<AtomicBool>,
    pipe: UnixStream,
}

impl Signals {
    fn install() -> Result<Self> {
        let (rx, tx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        tx.set_nonblocking(true)?;
        let flag = |sigs: &[i32]| -> Result<Arc<AtomicBool>> {
            let f = Arc::new(AtomicBool::new(false));
            for &s in sigs {
                signal_hook::flag::register(s, f.clone())?;
                signal_hook::low_level::pipe::register(s, tx.try_clone()?)?;
            }
            Ok(f)
        };
        Ok(Self {
            winch: flag(&[libc::SIGWINCH])?,
            chld: flag(&[libc::SIGCHLD])?,
            term: flag(&[libc::SIGTERM])?,
            // Told apart from SIGTERM: a hangup means the terminal is going
            // away, and a sleeping session then keeps its labels (see finish).
            hup: flag(&[libc::SIGHUP])?,
            sleep_now: flag(&[libc::SIGUSR1])?,
            wake_now: flag(&[libc::SIGUSR2])?,
            pipe: rx,
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        while nix::unistd::read(self.pipe.as_raw_fd(), &mut buf).is_ok_and(|n| n > 0) {}
    }
}

fn take(f: &AtomicBool) -> bool {
    f.swap(false, Ordering::SeqCst)
}

struct Child {
    /// The PTY leader (our direct child).
    pid: Pid,
    /// claude itself, the leader's child; looked up once it exists.
    claude: Option<Pid>,
    master: OwnedFd,
    /// Set once we asked it to exit for hibernation.
    stopping_since: Option<Instant>,
}

struct Waking {
    since: Instant,
    starts_before: u64,
    held_input: Vec<u8>,
    /// claude's output while it starts up and the held input is replayed.
    /// Shown in one go once it is ready, instead of the startup flicker and
    /// the input being retyped.
    output: Vec<u8>,
    /// claude's screen is showing: it wanted something from the user first.
    revealed: bool,
}

pub struct Session {
    agent: Agent,
    real: PathBuf,
    args: Vec<String>,
    exe: String,
    me: u32,
    cwd: PathBuf,
    track_timers: bool,
    orig_termios: Termios,
    parser: vt100::Parser<TitleCb>,
    child: Option<Child>,
    waking: Option<Waking>,
    asleep: bool,
    last_activity: Instant,
    /// `last_activity` before the latest burst of screen changes, and when
    /// the screen last changed.
    prev_activity: Instant,
    last_change: Instant,
    /// The compaction (its PreCompact time) already accounted for.
    compact_seen: f64,
    last_output: Instant,
    screen_hash: u64,
    /// When the user last typed; compared with the last submitted prompt to
    /// tell whether text may be sitting unsent in the prompt box.
    last_input_at: f64,
    status: Status,
    cfg: Config,
    /// While asleep: when to compact the conversation, the compaction
    /// running now (with its lock), and when it finished.
    compact_plan: Option<compact::Plan>,
    compactor: Option<(std::process::Child, std::fs::File)>,
    compacted_at: Option<f64>,
    /// The permission mode to wake in, read when it went to sleep.
    resume_mode: Option<String>,
    /// pi: the session file and working directory to resume, read when it
    /// went to sleep, and the last activity the extension reported.
    pi_resume: Option<(String, PathBuf)>,
    pi_seen_event: f64,
    /// Codex: the session log it has open (none before the first prompt),
    /// when that was last looked up, the last write to it already counted
    /// as activity, and the folder to resume in, read when it went to sleep.
    codex_log: Option<PathBuf>,
    codex_checked: Option<Instant>,
    codex_seen_write: f64,
    codex_cwd: Option<PathBuf>,
    /// Unsent text the prompt held when the session went to sleep: shown on
    /// the sleep screen and put back on wake.
    draft: Option<String>,
    /// Why the session is going to sleep: "idle", "rss", "pressure" or
    /// "forced". For the journal and `status`.
    sleep_reason: &'static str,
    /// The agent's process tree as last read: what it holds, and what was
    /// below the agent, to stop if it is still there once the agent is gone.
    tree_kb: u64,
    below: Vec<leftovers::Seen>,
    sampled: Option<Instant>,
    /// The memory check's last answer, and when it was made.
    short: Option<&'static str>,
    short_at: Option<Instant>,
    /// Helpers still running (leftover sweeps, the summary), kept to be reaped.
    sweepers: Vec<std::process::Child>,
    /// While asleep: what the conversation was about, once it is known.
    summary: summary::Summary,
    /// While asleep: the folder's git branch, and the last thing the person
    /// said with the agent's answer, shown until there is a summary.
    branch: Option<String>,
    last_exchange: Option<(String, String)>,
    /// While asleep: why the last key did not wake it.
    notice: Option<String>,
    /// Ctrl+C on the sleep screen: leave the session closed and exit.
    leaving: bool,
    /// The Claude pid and session last written as terminal labels.
    labelled: (Option<u32>, Option<String>),
    /// In a Herdr app terminal: the state the agent last reported to it
    /// ("working", "done", "idle"...), read from its output.
    in_hc: bool,
    reported: Option<String>,
    /// The terminal went away under the wrapper (hangup), rather than the
    /// wrapper being stopped in a terminal that lives on.
    hung_up: bool,
}

fn stdin() -> BorrowedFd<'static> {
    unsafe { BorrowedFd::borrow_raw(0) }
}

fn write_all(fd: RawFd, mut data: &[u8]) {
    while !data.is_empty() {
        match nix::unistd::write(unsafe { BorrowedFd::borrow_raw(fd) }, data) {
            Ok(n) => data = &data[n..],
            Err(Errno::EAGAIN | Errno::EINTR) => {
                let mut fds = [PollFd::new(unsafe { BorrowedFd::borrow_raw(fd) }, PollFlags::POLLOUT)];
                let _ = poll(&mut fds, PollTimeout::from(100u16));
            }
            Err(_) => return,
        }
    }
}

fn out(data: &[u8]) {
    write_all(1, data);
}

fn winsize() -> Winsize {
    let mut ws = Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe {
        let _ = get_winsize(0, &mut ws);
    }
    ws
}

fn rss_kb(pid: Pid) -> u64 {
    Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

fn child_of(parent: Pid) -> Option<Pid> {
    let o = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output().ok()?;
    String::from_utf8_lossy(&o.stdout).lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (pid, ppid) = (it.next()?, it.next()?);
        (ppid == parent.to_string()).then(|| pid.parse().ok().map(Pid::from_raw)).flatten()
    })
}

/// Background Bash/Monitor commands run as `bash -c source
/// .../shell-snapshots/...` under claude; MCP servers do not.
pub(crate) fn has_tool_processes(pid: Pid) -> bool {
    let Ok(o) = Command::new("ps").args(["-A", "-o", "ppid=,args="]).output() else { return false };
    String::from_utf8_lossy(&o.stdout).lines().any(|l| {
        let l = l.trim_start();
        let (ppid, args) = l.split_once(' ').unwrap_or((l, ""));
        ppid == pid.to_string() && args.contains("shell-snapshots")
    })
}

impl Session {
    pub fn new(agent: Agent, real: PathBuf, args: Vec<String>) -> Result<Self> {
        let ws = winsize();
        let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
        let me = std::process::id();
        let cwd = std::env::current_dir().unwrap_or_default();
        // A hold left by a wrapper that was killed, whose pid this one got.
        Hold::clear(me);
        Ok(Self {
            track_timers: agent == Agent::Claude && !args::has_own_settings(&args),
            agent,
            real,
            args,
            exe,
            me,
            orig_termios: termios::tcgetattr(stdin()).context("stdin is not a terminal")?,
            parser: new_parser(&ws),
            child: None,
            waking: None,
            asleep: false,
            last_activity: Instant::now(),
            prev_activity: Instant::now(),
            last_change: Instant::now(),
            compact_seen: 0.0,
            last_output: Instant::now(),
            screen_hash: 0,
            last_input_at: 0.0,
            status: Status {
                pid: me,
                agent: agent.name().into(),
                cwd: cwd.to_string_lossy().into_owned(),
                since: now(),
                herdr_pane: herdr::pane(),
                terminal: herdr::terminal(),
                ..Default::default()
            },
            cwd,
            cfg: Config::load(),
            compact_plan: None,
            compactor: None,
            compacted_at: None,
            resume_mode: None,
            pi_resume: None,
            pi_seen_event: 0.0,
            codex_log: None,
            codex_checked: None,
            codex_seen_write: 0.0,
            codex_cwd: None,
            draft: None,
            sleep_reason: "idle",
            tree_kb: 0,
            below: vec![],
            sampled: None,
            short: None,
            short_at: None,
            sweepers: vec![],
            summary: summary::Summary::default(),
            branch: None,
            last_exchange: None,
            notice: None,
            leaving: false,
            labelled: (None, None),
            in_hc: herdr::terminal().is_some(),
            reported: None,
            hung_up: false,
        })
    }

    fn pi_state(&self) -> PiState {
        PiState::load(&PiState::path(self.me))
    }

    fn hooks(&self) -> HookState {
        HookState::load(&HookState::path(self.me))
    }

    fn raw_mode(&self) {
        let mut raw = self.orig_termios.clone();
        termios::cfmakeraw(&mut raw);
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &raw);
    }

    fn cooked_mode(&self) {
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &self.orig_termios);
    }

    fn spawn(&mut self, claude_args: &[String], cwd: Option<&std::path::Path>) -> Result<()> {
        let ws = winsize();
        let pty = openpty(Some(&ws), None)?;
        let mut argv: Vec<String> = vec![];
        if self.track_timers {
            argv.push("--settings".into());
            argv.push(hook::settings_json(&self.exe, &HookState::path(self.me)));
        }
        match self.agent {
            Agent::Pi => {
                // Explicit -e paths load even with --no-extensions.
                argv.push("-e".into());
                argv.push(pi::extension_path().to_string_lossy().into_owned());
            }
            Agent::Claude => {
                // Reports the prompt draft and puts it back on resume.
                argv.push("--plugin-dir".into());
                argv.push(draft::claude_mod_dir().to_string_lossy().into_owned());
            }
            // Nothing to load into Codex: its screen and session log say enough.
            Agent::Codex => {}
        }
        argv.extend_from_slice(claude_args);
        // A report is this process's: never one left by the one before.
        let _ = std::fs::remove_file(draft::out_path(self.me));
        let slave = pty.slave;
        // A leader process owns the PTY session and runs claude beneath it;
        // see leader.rs for why claude cannot lead the session itself.
        let mut cmd = Command::new(&self.exe);
        cmd.arg("__pty-leader")
            .arg(&self.real)
            .args(&argv)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave.try_clone()?)
            .env("ELECTRIC_SHEEP_PID", self.me.to_string())
            .env("ELECTRIC_SHEEP_ARG0", self.agent.name());
        if self.agent == Agent::Pi {
            cmd.env(pi::STATE_ENV, PiState::path(self.me));
        }
        cmd.env(draft::OUT_ENV, draft::out_path(self.me)).env_remove(draft::IN_ENV);
        if draft::in_path(self.me).exists() {
            cmd.env(draft::IN_ENV, draft::in_path(self.me));
        }
        if let Some(dir) = cwd.filter(|d| d.is_dir()) {
            cmd.current_dir(dir);
        }
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::retry::spawn_now(&mut cmd).with_context(|| format!("starting {}", self.real.display()))?;
        drop(slave);
        nix::fcntl::fcntl(pty.master.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))?;
        self.parser = new_parser(&ws);
        self.child = Some(Child { pid: Pid::from_raw(child.id() as i32), claude: None, master: pty.master, stopping_since: None });
        self.status.child_pid = None;
        // A new process tree: nothing known about it yet.
        self.codex_checked = None;
        self.below.clear();
        self.sampled = None;
        self.short_at = None;
        Ok(())
    }

    /// Read the agent's process tree: what it holds in all, and what is
    /// below the agent. False when `ps` gave nothing.
    fn sample_tree(&mut self) -> bool {
        let Some(c) = &self.child else { return false };
        let procs = memory::table();
        if procs.is_empty() {
            return false;
        }
        self.tree_kb = memory::tree_kb(&procs, c.pid.as_raw() as u32);
        if let Some(agent) = c.claude {
            self.below = leftovers::below(&procs, agent.as_raw() as u32);
        }
        self.sampled = Some(Instant::now());
        true
    }

    /// How long the session may sit idle before it sleeps: the short wait
    /// when its processes hold too much or the machine is short on memory,
    /// the usual one otherwise. Sets why it would sleep.
    fn idle_limit(&mut self, idle: f64) -> f64 {
        let (usual, short) = (self.cfg.idle_minutes * 60.0, self.cfg.pressure_idle_minutes * 60.0);
        self.sleep_reason = "idle";
        if short >= usual || idle < short {
            return usual;
        }
        if self.short_at.is_none_or(|t| t.elapsed() >= SAMPLE_EVERY) {
            // The machine is only asked when the session's own size is fine.
            self.short = memory::short(&self.cfg, self.tree_kb, &memory::Pressure::default())
                .or_else(|| memory::short(&self.cfg, self.tree_kb, &memory::pressure()));
            self.short_at = Some(Instant::now());
        }
        match self.short {
            Some(why) => {
                self.sleep_reason = why;
                short
            }
            None => usual,
        }
    }

    /// Once the agent is gone: stop what it started and left running.
    fn sweep(&mut self) {
        let seen = std::mem::take(&mut self.below);
        if !self.cfg.cleanup_leftovers {
            return;
        }
        let session = self.status.session_id.as_deref();
        if let Some(child) = leftovers::sweep_later(&self.exe, self.me, session, &seen, &self.cfg.cleanup_keep) {
            self.sweepers.push(child);
        }
    }

    /// Ctrl+C on the sleep screen: the person wants the shell back, not the
    /// session. Say how to open the conversation again and exit; it stays
    /// saved, and so does a draft.
    fn leave(&mut self) -> i32 {
        self.stop_compacting();
        // Modes first: leaving the alternate screen also puts the cursor
        // back where it was saved, which would land the shell's prompt on
        // top of these lines. `finish` then leaves the screen alone.
        let mut s = format!("{RESET_MODES}\x1b[2J\x1b[H");
        s.push_str(&format!("{}: closed here, the conversation is saved.\r\n", env!("CARGO_PKG_NAME")));
        if let Some(cmd) = self.resume_command() {
            s.push_str(&format!("To open it again:\r\n\r\n  {cmd}\r\n"));
        }
        if let (Some(_), Some(id)) = (&self.draft, &self.status.session_id) {
            s.push_str(&format!("\r\nYour unsent draft is in {}\r\n", draft::kept_path(id).display()));
        }
        s.push_str("\r\n");
        out(s.as_bytes());
        journal("left", serde_json::json!({ "pid": self.me, "session": self.status.session_id, "resume": self.resume_command() }));
        130
    }

    /// What the sleep screen shows besides the summary: the folder's branch
    /// and the last exchange. Read once, when the session falls asleep.
    fn remember_where_it_stood(&mut self, session_id: &str) {
        self.branch = Command::new("git").args(["-C", &self.status.cwd, "branch", "--show-current"]).stderr(std::process::Stdio::null()).output().ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|b| !b.is_empty());
        self.last_exchange = match self.agent {
            Agent::Pi => None,
            agent => summary::last_exchange_of(session_id, agent.name()),
        };
    }

    /// Have the sleeping conversation summarized for its sleep screen; one
    /// made since it last changed is shown at once.
    fn summarize(&mut self, session_id: &str) {
        self.remember_where_it_stood(session_id);
        // Claude writes the summary, so a Codex conversation would leave for
        // another company's model: only when asked for (`summary_codex`).
        // And not while the machine is short on memory: every session going
        // to sleep at once would each start a claude to summarize it.
        let wanted = match self.agent {
            Agent::Codex => self.cfg.summary && self.cfg.summary_codex,
            _ => self.cfg.summary,
        };
        if !wanted || self.sleep_reason == "pressure" {
            self.summary = summary::Summary::default();
            return;
        }
        // Claude writes the summary, whoever's conversation it is.
        let claude = match self.agent {
            Agent::Claude => Some(self.real.clone()),
            _ => args::find_real_claude(self.cfg.real_claude.as_deref(), args::Wait::No),
        };
        if let Some(claude) = claude
            && let Some(child) = summary::start(&self.exe, session_id, &claude, self.agent.name())
        {
            self.sweepers.push(child);
        }
        self.summary = summary::read(session_id);
    }

    /// Tell Herdr the session sleeps. Its app lists a Claude session under
    /// Sleeping from the labels; the status the agent last reported would
    /// otherwise stand for as long as it sleeps, so it is set to idle, and
    /// "finished, nobody looked yet" is kept as a label instead.
    fn mark_asleep(&mut self) {
        let unseen = self.reported.as_deref() == Some("done");
        let asleep = match (&self.status.session_id, self.agent) {
            (Some(id), Agent::Claude | Agent::Codex) => {
                Some(herdr::Asleep { agent: self.agent.name(), session_id: id, title: &self.status.title, cwd: &self.status.cwd, unseen, since: self.status.since })
            }
            _ => None,
        };
        herdr::mark_asleep(self.agent.name(), asleep.as_ref());
        // Under the name the agent itself reports with.
        let app = match self.agent {
            Agent::Claude => Some("claude-code"),
            Agent::Codex => Some("codex"),
            Agent::Pi => None,
        };
        if self.in_hc && let Some(app) = app && self.reported.take().is_some() {
            out(&herdr::report_idle(app));
        }
    }

    /// Tell Herdr which Claude and which conversation this terminal holds,
    /// when either changed.
    fn label(&mut self) {
        if self.agent != Agent::Claude {
            return;
        }
        let current = (self.status.child_pid, self.status.session_id.clone());
        if current != self.labelled {
            herdr::label_session(current.0, current.1.as_deref());
            self.labelled = current;
        }
    }

    /// The flags Claude is resumed with: its own, the permission mode it
    /// was left in and the folders added since.
    fn resume_flags(&self) -> Option<Vec<String>> {
        match self.agent {
            Agent::Claude => Some(args::for_resume(&self.args, self.resume_mode.as_deref(), &self.hooks().added_dirs)),
            Agent::Codex => Some(codex::resume_args(&self.args, &self.cwd)),
            Agent::Pi => None,
        }
    }

    /// The command that reopens this conversation by hand, for the journal.
    fn resume_command(&self) -> Option<String> {
        let id = self.status.session_id.as_deref()?;
        let flags = self.resume_flags()?;
        let (argv, cwd) = match self.agent {
            Agent::Codex => {
                let cwd = self.codex_cwd.as_ref().map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|| self.status.cwd.clone());
                ([vec!["codex".to_string(), "resume".to_string()], flags, vec![id.to_string()]].concat(), cwd)
            }
            _ => ([vec!["claude".to_string()], flags, vec!["--resume".to_string(), id.to_string()]].concat(), self.status.cwd.clone()),
        };
        let argv: Vec<String> = argv.iter().map(|a| args::shell_quote(a)).collect();
        Some(format!("cd {} && {}", args::shell_quote(&cwd), argv.join(" ")))
    }

    pub fn run(mut self) -> Result<i32> {
        let signals = Signals::install()?;
        match self.agent {
            Agent::Claude => detect::refresh_in_background("claude"),
            Agent::Codex => detect::refresh_in_background("codex"),
            Agent::Pi => {}
        }
        self.raw_mode();
        let first_args = self.args.clone();
        if let Err(e) = self.spawn(&first_args, None) {
            self.cooked_mode();
            return Err(e);
        }
        let code = self.event_loop(&signals);
        self.finish();
        Ok(code)
    }

    fn finish(&mut self) {
        if !self.leaving {
            out(RESET_MODES.as_bytes());
        }
        self.cooked_mode();
        if self.labelled != (None, None) {
            herdr::label_session(None, None);
        }
        // Stopped while asleep, in a terminal that lives on: nothing holds
        // the session here any more. After a hangup (the terminal closed, the
        // machine going down) the labels stay: they are how a terminal that
        // comes back knows it held a sleeping session (`asleep <id>`).
        if self.asleep && !self.hung_up {
            herdr::mark_awake(self.agent.name());
        }
        crate::state::cleanup(self.me);
    }

    /// Start on the sleep screen with no Claude running, for a conversation
    /// that was asleep when its wrapper was lost (a reboot): it comes back
    /// asleep instead of being resumed, and wakes on a key like any other.
    pub fn run_asleep(mut self, session_id: String, title: Option<String>, since: Option<f64>) -> Result<i32> {
        let transcript = match self.agent {
            Agent::Codex => codex::log_of(&session_id),
            _ => crate::state::transcript_path(&session_id),
        }
        .with_context(|| format!("no saved conversation for session {session_id}"))?;
        if self.agent == Agent::Codex {
            self.codex_cwd = codex::cwd_of(&transcript);
        }
        let signals = Signals::install()?;
        detect::refresh_in_background(self.agent.name());
        self.raw_mode();
        self.asleep = true;
        self.status.asleep = true;
        // Asleep since when it first fell asleep, if the caller knows.
        self.status.since = since.filter(|s| *s > 0.0 && *s <= now()).unwrap_or_else(now);
        self.status.title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| session_id.clone());
        if self.agent == Agent::Claude {
            self.resume_mode = crate::state::last_permission_mode(&transcript, &session_id);
        }
        self.draft = draft::kept(&session_id);
        self.summarize(&session_id);
        self.status.session_id = Some(session_id);
        self.draw_sleep_screen();
        self.mark_asleep();
        self.label();
        self.status.save();
        let code = self.event_loop(&signals);
        self.finish();
        Ok(code)
    }

    fn event_loop(&mut self, signals: &Signals) -> i32 {
        let mut buf = vec![0u8; 64 * 1024];
        let mut last_tick = Instant::now();
        loop {
            let master_fd = self.child.as_ref().map(|c| c.master.as_raw_fd());
            let mut fds = vec![
                PollFd::new(stdin(), PollFlags::POLLIN),
                PollFd::new(signals.pipe.as_fd(), PollFlags::POLLIN),
            ];
            if let Some(fd) = master_fd {
                fds.push(PollFd::new(unsafe { BorrowedFd::borrow_raw(fd) }, PollFlags::POLLIN));
            }
            let timeout = if self.waking.is_some() { WAKE_POLL } else { TICK };
            let _ = poll(&mut fds, PollTimeout::from(timeout.as_millis() as u16));
            let ready = |i: usize| fds.get(i).and_then(|f| f.revents()).is_some_and(|r| !r.is_empty());
            let (stdin_ready, sig_ready, master_ready) = (ready(0), ready(1), ready(2));
            drop(fds);

            if sig_ready {
                signals.drain();
            }
            if master_ready {
                self.pump_output(&mut buf);
            }
            if stdin_ready {
                match nix::unistd::read(0, &mut buf) {
                    Ok(0) | Err(Errno::EIO) => return self.shutdown(Signal::SIGHUP),
                    Ok(n) => self.on_input(&buf[..n]),
                    Err(_) => {}
                }
            }
            if self.leaving {
                return self.leave();
            }
            if take(&signals.winch) {
                self.resize();
            }
            if take(&signals.hup) {
                return self.shutdown(Signal::SIGHUP);
            }
            if take(&signals.term) {
                return self.shutdown(Signal::SIGTERM);
            }
            if take(&signals.chld)
                && let Some(code) = self.reap() {
                    return code;
                }
            if take(&signals.wake_now) && self.asleep {
                self.wake(vec![]);
            }
            if take(&signals.sleep_now) {
                self.try_hibernate(true);
            }
            if self.waking.is_some() {
                self.check_ready();
            }
            if last_tick.elapsed() >= TICK {
                last_tick = Instant::now();
                self.tick();
            }
        }
    }

    fn pump_output(&mut self, buf: &mut [u8]) {
        let Some(child) = &self.child else { return };
        let (fd, stopping) = (child.master.as_raw_fd(), child.stopping_since.is_some());
        loop {
            match nix::unistd::read(fd, buf) {
                Ok(0) | Err(_) => return, // EAGAIN, or EIO once claude exits
                Ok(n) => {
                    self.last_output = Instant::now();
                    if stopping {
                        continue; // claude's goodbye text; the sleep screen replaces it
                    }
                    if self.in_hc && let Some(state) = herdr::reported_state(&buf[..n]) {
                        self.reported = Some(state);
                    }
                    self.parser.process(&buf[..n]);
                    match &mut self.waking {
                        Some(w) if !w.revealed => w.output.extend_from_slice(&buf[..n]),
                        _ => out(&buf[..n]),
                    }
                }
            }
        }
    }

    /// Stop holding claude's output back: clear the resume screen and show
    /// everything claude drew since it started.
    fn reveal(&mut self) {
        if let Some(w) = &mut self.waking
            && !w.revealed {
                w.revealed = true;
                out(b"\x1b[2J\x1b[H");
                out(&std::mem::take(&mut w.output));
                herdr::mark_awake(self.agent.name());
            }
    }

    fn on_input(&mut self, data: &[u8]) {
        if self.asleep {
            let keys = without_terminal_reports(data);
            if CTRL_C.contains(&keys.as_slice()) {
                self.leaving = true;
            } else if !keys.is_empty() {
                self.wake(keys);
            }
        } else if let Some(w) = &mut self.waking
            && !w.revealed {
            w.held_input.extend_from_slice(data);
            self.draw_waking_screen();
        } else if let Some(child) = &self.child
            && child.stopping_since.is_none() {
                write_all(child.master.as_raw_fd(), data);
                self.last_activity = Instant::now();
                self.last_input_at = now();
            }
    }

    fn resize(&mut self) {
        let ws = winsize();
        self.parser.screen_mut().set_size(nz(ws.ws_row), nz(ws.ws_col));
        if let Some(c) = &self.child {
            unsafe {
                let _ = set_winsize(c.master.as_raw_fd(), &ws);
            }
        } else if self.asleep {
            self.draw_sleep_screen();
        }
    }

    /// Returns the exit code when the session is over.
    fn reap(&mut self) -> Option<i32> {
        let child = self.child.as_ref()?;
        let status = waitpid(child.pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)).ok()?;
        match status {
            WaitStatus::Stopped(..) => {
                self.suspend();
                None
            }
            WaitStatus::Exited(_, code) => self.child_gone(code),
            WaitStatus::Signaled(_, sig, _) => self.child_gone(128 + sig as i32),
            _ => None,
        }
    }

    fn child_gone(&mut self, code: i32) -> Option<i32> {
        let mut buf = vec![0u8; 64 * 1024];
        self.pump_output(&mut buf); // flush claude's last words to the terminal
        self.reveal(); // a resume that failed: show why
        self.waking = None;
        self.status.waking = false;
        let hibernating = self.child.as_ref().is_some_and(|c| c.stopping_since.is_some());
        self.child = None;
        self.status.child_pid = None;
        self.status.stopping = false;
        self.sweep();
        if !hibernating {
            return Some(code); // the user quit claude
        }
        self.asleep = true;
        self.status.asleep = true;
        self.status.since = now();
        self.status.slept_for = Some(self.sleep_reason.to_string());
        self.compacted_at = None;
        let id = self.status.session_id.clone().unwrap_or_default();
        if self.agent == Agent::Pi && self.cfg.sleep_with_draft {
            self.draft = self.last_draft().or(self.draft.take());
        }
        match &self.draft {
            Some(d) => {
                log(&format!("asleep with a draft of {} chars", d.len()));
                // The wrapper may not live to hand it back (a reboot, a kill).
                draft::keep(&id, d, &self.status.cwd);
            }
            // One kept from an earlier sleep would come back as this one's.
            None => draft::forget(&id),
        }
        if self.agent == Agent::Codex {
            self.summarize(&id);
        }
        if self.agent == Agent::Claude {
            self.resume_mode = crate::state::transcript_path(&id).and_then(|t| crate::state::last_permission_mode(&t, &id));
            self.compact_plan = compact::plan(&id, &self.cwd);
            if let Some(p) = &self.compact_plan {
                log(&format!("will compact {} tokens in {:.0}s", p.tokens, p.at - now()));
            }
            self.summarize(&id);
        }
        self.draw_sleep_screen();
        self.mark_asleep();
        self.label();
        self.status.save();
        journal("sleep", serde_json::json!({
            "pid": self.me,
            "agent": self.agent.name(),
            "session": self.status.session_id,
            "title": self.status.title,
            "cwd": self.status.cwd,
            "terminal": self.status.terminal,
            "reason": self.sleep_reason,
            "freed_mb": self.status.freed_kb / 1024,
            "draft_chars": self.draft.as_ref().map(|d| d.chars().count()),
            "flags": self.resume_flags(),
            "resume": self.resume_command(),
        }));
        None
    }

    /// Claude handled Ctrl+Z and stopped, so the PTY leader stopped. Stop too
    /// so the shell gets the terminal back; on `fg`, resume claude.
    fn suspend(&mut self) {
        self.cooked_mode();
        let _ = kill(Pid::from_raw(0), Signal::SIGSTOP); // our process group
        // Continued by `fg`.
        self.raw_mode();
        if let Some(c) = &self.child {
            let _ = kill(c.pid, Signal::SIGCONT);
            // Nudge a full redraw: claude repaints on a size change.
            let real = winsize();
            let shrunk = Winsize { ws_row: real.ws_row.saturating_sub(1).max(1), ..real };
            unsafe {
                let _ = set_winsize(c.master.as_raw_fd(), &shrunk);
                let _ = set_winsize(c.master.as_raw_fd(), &real);
            }
        }
    }

    fn shutdown(&mut self, sig: Signal) -> i32 {
        self.hung_up = sig == Signal::SIGHUP;
        self.stop_compacting();
        let Some(pid) = self.child.as_ref().map(|c| c.pid) else { return 128 + sig as i32 };
        self.reveal();
        self.sample_tree(); // what is below the agent now, for the sweep
        let agent = self.child.as_ref().and_then(|c| c.claude);
        let _ = kill(pid, sig);
        let mut buf = vec![0u8; 64 * 1024];
        let deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < deadline {
            // Pass claude's cleanup output through so it can restore the terminal.
            self.pump_output(&mut buf);
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    self.pump_output(&mut buf);
                    self.sweep();
                    return 128 + sig as i32;
                }
            }
        }
        let _ = kill(pid, Signal::SIGKILL);
        if let Some(agent) = agent {
            let _ = killpg(agent, Signal::SIGKILL); // the agent leads its own group
        }
        self.sweep();
        128 + sig as i32
    }

    /// The visible screen as plain text, the input herdr's rules expect.
    fn screen_text(&self) -> String {
        let s = self.parser.screen();
        s.rows(0, s.size().1.get()).map(|r| r.trim_end().to_string()).collect::<Vec<_>>().join("\n")
    }

    fn detect(&self) -> detect::Detection {
        let rules = if self.agent == Agent::Codex { detect::codex() } else { detect::claude() };
        rules.detect(&self.screen_text(), &self.parser.callbacks().title)
    }

    fn title(&self) -> String {
        if self.agent == Agent::Pi {
            let t = self.pi_state().title.unwrap_or_default();
            return if t.is_empty() { self.status.session_id.clone().unwrap_or_default() } else { t };
        }
        let t = self.parser.callbacks().title.trim();
        // Codex: "<what it is about> | <folder>".
        let t = if self.agent == Agent::Codex { t.rsplit_once(" | ").map_or(t, |(about, _)| about) } else { t };
        // Drop the agent's status glyph (spinner, ✳) before the session title.
        let t = t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
        if t.is_empty() { self.status.session_id.clone().unwrap_or_default() } else { t.to_string() }
    }

    /// While resuming: once claude is ready, replay the held input, then
    /// show the result.
    fn check_ready(&mut self) {
        let Some(w) = &self.waking else { return };
        let (elapsed, starts_before) = (w.since.elapsed(), w.starts_before);
        if self.last_output.elapsed() < READY_QUIET && elapsed < READY_TIMEOUT {
            return;
        }
        let (ready, state) = match self.agent {
            Agent::Claude => {
                let started = !self.track_timers || self.hooks().session_starts > starts_before;
                // Ready once claude has drawn its prompt box and is not busy. An
                // empty screen also classifies as idle, so the box is required.
                let text = self.screen_text();
                let state = self.detect().state;
                (started && state == detect::State::Idle && detect::prompt_box_body(&text).is_some(), state)
            }
            Agent::Codex => {
                // Ready once its composer is on screen and it is not busy.
                let state = self.detect().state;
                (state == detect::State::Idle && detect::codex_composer_visible(&self.screen_text()), state)
            }
            Agent::Pi => {
                // The state file was cleared before the resume: a session_start
                // in it is the new pi's, and pi has drawn its editor once quiet.
                let st = self.pi_state();
                let state = if st.dialogs > 0 { detect::State::Blocked } else { detect::State::Unknown };
                (st.starts > 0 && !st.busy && st.dialogs == 0, state)
            }
        };
        if ready && self.draft.is_some() {
            // The draft goes back before any held key, so those land after it.
            match self.draft_restored() {
                None if elapsed < DRAFT_WAIT => return,
                Some(true) => log("draft put back"),
                _ => {
                    // The mod or extension couldn't: paste it, newlines as
                    // newlines (bracketed paste), never as Enter.
                    log("draft not put back by the agent; pasting it");
                    let bracketed = self.parser.screen().bracketed_paste();
                    if let (Some(d), Some(c)) = (&self.draft, &self.child) {
                        write_all(c.master.as_raw_fd(), &draft::paste(d, bracketed));
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    self.pump_output(&mut vec![0u8; 64 * 1024]);
                }
            }
            self.draft = None;
            let _ = std::fs::remove_file(draft::in_path(self.me));
            draft::forget(self.status.session_id.as_deref().unwrap_or_default());
        }
        if ready {
            log(&format!("ready after {:.2}s", elapsed.as_secs_f64()));
            let held = std::mem::take(&mut self.waking.as_mut().unwrap().held_input);
            if !held.is_empty() {
                self.replay(&held);
                // Let the echo of the last keys land before showing the screen.
                std::thread::sleep(Duration::from_millis(100));
                self.pump_output(&mut vec![0u8; 64 * 1024]);
                self.last_input_at = now();
            }
            self.finish_waking();
            return;
        }
        // A login, trust or other dialog came up first: show it and pass keys
        // through. The held input waits for the prompt box.
        if state == detect::State::Blocked || elapsed >= REVEAL_AFTER {
            if !self.waking.as_ref().is_some_and(|w| w.revealed) {
                log(&format!("revealed after {:.2}s: {} is {state:?}", elapsed.as_secs_f64(), self.agent.name()));
            }
            self.reveal();
        }
        // Never type held keys into whatever is on screen now.
        if elapsed >= READY_TIMEOUT {
            if self.draft.take().is_some() {
                log(&format!("not ready in time; the draft is left in {}", draft::in_path(self.me).display()));
            }
            log("not ready in time; held input dropped");
            self.finish_waking();
        }
    }

    fn finish_waking(&mut self) {
        self.reveal();
        self.waking = None;
        self.last_activity = Instant::now();
        self.status.waking = false;
        self.status.save();
    }

    fn tick(&mut self) {
        self.sweepers.retain_mut(|c| c.try_wait().ok().flatten().is_none());
        if self.waking.is_some() {
            return;
        }
        if let Some(c) = &mut self.child
            && let Some(since) = c.stopping_since {
                if since.elapsed() >= KILL_GRACE {
                    let _ = kill(c.pid, Signal::SIGKILL);
                    // The leader forwards SIGTERM only; the agent leads its
                    // own process group and would outlive a killed leader.
                    if let Some(agent) = c.claude {
                        let _ = killpg(agent, Signal::SIGKILL);
                    }
                }
                return;
            }
        if self.asleep {
            self.tick_asleep();
            return;
        }
        if self.child.is_none() {
            return;
        }
        if let Some(c) = &mut self.child
            && c.claude.is_none()
        {
            c.claude = child_of(c.pid);
            self.status.child_pid = c.claude.map(|p| p.as_raw() as u32);
        }
        if self.sampled.is_none_or(|t| t.elapsed() >= SAMPLE_EVERY) {
            self.sample_tree();
        }
        if self.agent == Agent::Pi {
            self.tick_pi();
            return;
        }
        if self.agent == Agent::Codex {
            self.tick_codex();
            return;
        }

        // Claude compacting the conversation on its own, as it does to an
        // idle session before the prompt cache expires, is housekeeping, not
        // use: its screen changes don't restart the idle clock. Undo a bump
        // from its first frames if they were drawn before the hook ran.
        let hooks = self.hooks();
        let compacting = hooks.compacting(now());
        if hooks.compact_started > self.compact_seen {
            self.compact_seen = hooks.compact_started;
            let started = Instant::now() - Duration::from_secs_f64((now() - hooks.compact_started).max(0.0));
            if self.last_input_at < hooks.compact_started && self.last_activity + BURST_GAP > started {
                self.last_activity = self.prev_activity.min(self.last_activity);
            }
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // The footer under the prompt box (status line, notices) redraws on
        // its own; only the conversation and the prompt count as activity.
        detect::through_prompt_box(&self.parser.screen().contents()).hash(&mut h);
        let hash = h.finish();
        if hash != self.screen_hash {
            self.screen_hash = hash;
            if !compacting {
                if self.last_change.elapsed() >= BURST_GAP {
                    self.prev_activity = self.last_activity;
                }
                self.last_activity = self.last_activity.max(self.last_output);
            }
            self.last_change = Instant::now();
            self.status.held_by = None; // re-evaluated once idle again
        }
        if let Some(id) = hooks.session_id {
            self.status.session_id = Some(id);
        }
        self.label();
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.idle_limit(idle) {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// Whether a Claude draft keeps the session awake, and why.
    fn claude_draft_hold(&self) -> Option<String> {
        let held = Some("unsent text in the prompt".to_string());
        if !self.cfg.sleep_with_draft {
            return held;
        }
        let Some(report) = draft::ClaudeReport::load(&draft::out_path(self.me)) else {
            return held; // the mod isn't reporting (an older Claude, mods off)
        };
        if report.at / 1000.0 < self.last_input_at {
            return Some("typing".into()); // keys the mod hasn't seen yet
        }
        draft::unrestorable(&report.text).map(|why| format!("unsent text in the prompt ({why})"))
    }

    /// The draft as last reported: read just before stopping the agent
    /// (which held_by checked is newer than the last key), and for pi again
    /// once it exited, from its shutdown report.
    fn last_draft(&self) -> Option<String> {
        let text = match self.agent {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me))?.text,
            Agent::Pi => self.pi_state().draft_text,
            // Not readable for Codex: a draft keeps it awake instead.
            Agent::Codex => return None,
        };
        (!text.trim().is_empty()).then_some(text)
    }

    /// While waking with a draft: put back yet, or given up on (and pasted).
    fn draft_restored(&self) -> Option<bool> {
        let restored = match self.agent {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me)).map_or(0.0, |r| r.restored),
            Agent::Pi => self.pi_state().draft_restored,
            Agent::Codex => 0.0,
        };
        (restored != 0.0).then_some(restored > 0.0)
    }

    /// Codex's idle clock runs from the last key typed, the last write to
    /// its session log (a prompt, an answer, a tool call) and any moment its
    /// screen shows it working or waiting on the person. The screen alone
    /// is not used: its footer and hints can change with nothing happening.
    fn tick_codex(&mut self) {
        // The log appears with the first prompt, and is another one after
        // /new or a switch to another session.
        let every = if self.codex_log.is_some() { SAMPLE_EVERY } else { Duration::from_secs(5) };
        if self.codex_checked.is_none_or(|t| t.elapsed() >= every)
            && let Some(pid) = self.child.as_ref().and_then(|c| c.claude)
        {
            self.codex_checked = Some(Instant::now());
            if let Some(log) = codex::open_log(pid.as_raw() as u32) {
                if self.codex_log.as_ref() != Some(&log) {
                    self.codex_seen_write = 0.0;
                }
                self.status.session_id = codex::session_id_of(&log);
                self.codex_log = Some(log);
            }
        }
        if let Some(at) = self.codex_log.as_deref().and_then(codex::written_at)
            && at > self.codex_seen_write
        {
            self.codex_seen_write = at;
            let ago = Duration::from_secs_f64((now() - at).max(0.0));
            let when = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
            self.last_activity = self.last_activity.max(when);
            self.status.held_by = None; // re-evaluated once idle again
        }
        if self.detect().state != detect::State::Idle {
            self.last_activity = Instant::now();
        }
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.idle_limit(idle) {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// Whether Codex's composer holds text the person typed. An empty one
    /// shows a dimmed hint ("Ask Codex to do anything"), which is not
    /// theirs. None when the composer cannot be found on the screen.
    fn codex_has_draft(&self) -> Option<bool> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let row = (0..rows.get()).rev().find(|r| screen.cell(*r, 0).is_some_and(|c| c.contents() == "›"))?;
        Some((2..cols.get()).filter_map(|col| screen.cell(row, col)).any(|c| !c.contents().trim().is_empty() && !c.dim()))
    }

    /// Why a Codex session cannot sleep right now, if anything.
    fn codex_held_by(&self) -> Option<String> {
        // Nothing to resume before the first prompt: no session exists yet.
        let Some(log) = &self.codex_log else { return Some("no session yet".into()) };
        let d = self.detect();
        if d.state != detect::State::Idle {
            let state = format!("{:?}", d.state).to_lowercase();
            return Some(match d.rule {
                Some(rule) => format!("codex {state} ({rule})"),
                None => format!("codex {state}"),
            });
        }
        // Its own record, as a second opinion on the screen.
        if codex::turn_running(log) {
            return Some("codex says a turn is running".into());
        }
        // Commands it left running in background terminals (a dev server, a
        // long test) end with it, and a resume does not start them again.
        // Its own line on the screen says so; its processes are the second
        // opinion, for when that line is off screen.
        if codex::says_background(&self.screen_text())
            || self.child.as_ref().and_then(|c| c.claude).is_some_and(|p| codex::has_background_terminals(p.as_raw() as u32))
        {
            return Some("background terminal".into());
        }
        // Text in the composer is a draft, and Codex has no way to hand one
        // back after a resume. The log's time says nothing here: an answer
        // arriving after the person typed moves it too. Only when the
        // composer cannot be found does "typed since the conversation last
        // moved" stand in for it.
        let typed_since = self.last_input_at > codex::written_at(log).unwrap_or(0.0);
        if self.codex_has_draft().unwrap_or(typed_since) {
            return Some("unsent text in the prompt".into());
        }
        None
    }

    /// pi's idle clock runs from the last key typed and the last thing the
    /// extension reported (a prompt, a run ending, compaction), not from the
    /// screen: pi's footer and prompt-cache refreshes are not use.
    fn tick_pi(&mut self) {
        let st = self.pi_state();
        if st.last_event > self.pi_seen_event {
            self.pi_seen_event = st.last_event;
            let ago = Duration::from_secs_f64((now() - st.last_event).max(0.0));
            let at = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
            self.last_activity = self.last_activity.max(at);
            self.status.held_by = None; // re-evaluated once idle again
        }
        if st.busy || st.compacting || st.dialogs > 0 {
            self.last_activity = Instant::now();
        }
        if st.session_id.is_some() {
            self.status.session_id = st.session_id.clone();
        }
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.idle_limit(idle) {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// Why the session cannot sleep right now, if anything.
    fn held_by(&self) -> Option<String> {
        if !self.cfg.enabled {
            // A file that cannot be read turns sleeping off (Config::parse).
            return Some(if self.cfg.error.is_some() { "config file has an error" } else { "disabled in config" }.into());
        }
        if self.cfg.excludes(&self.cwd) {
            return Some("excluded directory".into());
        }
        // Another program's say-so (`electric-sheep hold`): on screen,
        // pinned, never to sleep.
        if let Some(hold) = Hold::active(self.me) {
            return Some(hold.why());
        }
        if self.agent == Agent::Pi {
            let st = self.pi_state();
            let draft_ok = self.cfg.sleep_with_draft && st.polled_at >= self.last_input_at;
            if let Some(why) = st.held_by(draft_ok) {
                return Some(why);
            }
            return None;
        }
        if self.agent == Agent::Codex {
            return self.codex_held_by();
        }
        if !self.track_timers {
            return Some("--settings passed; cannot track timers".into());
        }
        let hooks = self.hooks();
        let Some(id) = hooks.session_id.as_deref() else {
            return Some("no session id yet".into());
        };
        // Resuming needs the saved conversation; a session can also switch to
        // another one (Claude's agents panel) without a new SessionStart.
        if crate::state::transcript_path(id).is_none() {
            return Some("no saved conversation for this session".into());
        }
        let timers = hooks.pending_timers();
        if !timers.is_empty() {
            return Some(timers.join(", "));
        }
        // Remote Control reaches the session through this process, from
        // claude.ai or the phone; asleep, it would show as offline.
        let claude = self.child.as_ref().and_then(|c| c.claude);
        if args::has_remote_control(&self.args)
            || claude.and_then(|p| crate::state::claude_registry(p.as_raw() as u32))
                .is_some_and(|r| r["bridgeSessionId"].is_string())
        {
            return Some("Remote Control is on".into());
        }
        let d = self.detect();
        if d.state != detect::State::Idle {
            let state = format!("{:?}", d.state).to_lowercase();
            return Some(match d.rule {
                Some(rule) => format!("claude {state} ({rule})"),
                None => format!("claude {state}"),
            });
        }
        // Claude's own word, as a second opinion: the screen rules can miss
        // a dialog they have never seen, or a background agent with nothing
        // on screen to show for it.
        if let Some(status) = claude.and_then(|p| crate::state::claude_status(p.as_raw() as u32))
            && status != "idle"
        {
            return Some(format!("claude says it is {status}"));
        }
        // Typed since the last submitted prompt: unless the prompt box is
        // visibly empty, assume a draft is waiting.
        // With the mod's report of the box, newer than the last key, the
        // draft sleeps and comes back with the session.
        if self.last_input_at > hooks.last_submit {
            let text = self.screen_text();
            let empty = detect::prompt_box_body(&text)
                .is_some_and(detect::prompt_is_empty);
            if !empty && let Some(why) = self.claude_draft_hold() {
                return Some(why);
            }
        }
        if self.child.as_ref().and_then(|c| c.claude).is_some_and(has_tool_processes) {
            return Some("background shell".into());
        }
        None
    }

    /// While asleep, compact the conversation when Claude would have, had it
    /// stayed open: one headless `/compact` before the prompt cache expires.
    fn tick_asleep(&mut self) {
        if self.summary.pending
            && let Some(id) = self.status.session_id.clone()
        {
            let latest = summary::read(&id);
            if latest != self.summary {
                self.summary = latest;
                self.draw_sleep_screen();
            }
        }
        if let Some((child, _)) = &mut self.compactor {
            let Ok(Some(exit)) = child.try_wait() else { return };
            log(&format!("compaction finished: {exit}"));
            self.compactor = None; // releases the lock
            self.status.held_by = None;
            if exit.success() {
                self.compacted_at = Some(now());
                self.draw_sleep_screen();
            }
            self.status.save();
            return;
        }
        let Some(plan) = &self.compact_plan else { return };
        let t = now();
        if t < plan.at {
            return;
        }
        self.cfg = Config::load();
        if t > plan.deadline || !self.cfg.compact_while_asleep {
            self.compact_plan = None;
            return;
        }
        let Some(id) = self.status.session_id.clone() else { return };
        // Opened in another terminal meanwhile: it is that claude's to
        // compact. Or it was used there and closed: plan again.
        if crate::state::session_open_elsewhere(&id, None) {
            log("not compacting: the session is open elsewhere");
            self.compact_plan = None;
            return;
        }
        let cwd = match compact::plan(&id, &self.cwd) {
            Some(fresh) if fresh.at <= t => fresh.cwd,
            fresh => {
                self.compact_plan = fresh;
                return;
            }
        };
        // Another session may hold the lock; try again next tick.
        if let Some(running) = compact::start(&self.real, &args::resume_args(&self.args), &id, &cwd) {
            log("compacting");
            self.compactor = Some(running);
            self.compact_plan = None;
            self.status.held_by = Some("compacting".into());
            self.status.save();
        }
    }

    /// Waking or exiting: a compaction still running is abandoned. Claude
    /// writes the compacted conversation only once it has the summary.
    fn stop_compacting(&mut self) {
        let Some((mut child, _lock)) = self.compactor.take() else { return };
        let pid = Pid::from_raw(child.id() as i32);
        let _ = kill(pid, Signal::SIGTERM);
        for _ in 0..40 {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        log("compaction stopped");
        self.status.held_by = None;
    }

    fn try_hibernate(&mut self, forced: bool) {
        if self.asleep || self.waking.is_some() {
            return;
        }
        let Some((pid, agent)) = self.child.as_ref().filter(|c| c.stopping_since.is_none()).map(|c| (c.pid, c.claude)) else {
            return;
        };
        self.status.held_by = self.held_by();
        if let Some(why) = self.status.held_by.clone() {
            if forced {
                self.status.refused = Some((now(), why.clone()));
                self.status.save();
                journal("refused", serde_json::json!({ "pid": self.me, "session": self.status.session_id, "why": why }));
            }
            return;
        }
        if forced {
            self.sleep_reason = "forced";
        }
        // The whole tree, read now: it is what sleeping frees, and what is
        // below the agent is what the sweep looks for afterwards.
        self.status.freed_kb = if self.sample_tree() { self.tree_kb } else { rss_kb(pid) + agent.map(rss_kb).unwrap_or(0) };
        self.draft = if self.cfg.sleep_with_draft { self.last_draft() } else { None };
        if self.agent == Agent::Pi {
            let st = self.pi_state();
            let cwd = st.cwd.map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
            self.pi_resume = st.session_file.map(|f| (f, cwd));
            self.status.session_id = st.session_id.or(self.status.session_id.take());
        }
        if self.agent == Agent::Codex {
            // Codex resumes a session from the folder it ran in.
            self.codex_cwd = self.codex_log.as_deref().and_then(codex::cwd_of);
        }
        self.status.title = self.title();
        if let Some(c) = &mut self.child {
            c.stopping_since = Some(Instant::now());
        }
        // Known before the agent has exited: `sleep` reports it.
        self.status.stopping = true;
        self.status.save();
        let _ = kill(pid, Signal::SIGTERM);
    }

    /// Write input held during a resume. Claude reads text and Enter arriving
    /// in one chunk as a paste, where Enter is a newline rather than submit, so
    /// each Enter goes in its own write after a pause, as if typed.
    ///
    /// Before each Enter, look at the screen: if the text went into Claude's
    /// agents panel instead of the prompt (keyboard focus can sit on the panel
    /// with nothing on screen showing it), Enter would start a background agent
    /// task. Close the panel and drop the rest rather than submit there.
    fn replay(&mut self, data: &[u8]) {
        let Some(fd) = self.child.as_ref().map(|c| c.master.as_raw_fd()) else { return };
        let mut buf = vec![0u8; 64 * 1024];
        let (mut start, mut i) = (0, 0);
        while i < data.len() {
            let Some(enter) = ENTERS.iter().find(|e| data[i..].starts_with(e)) else {
                i += 1;
                continue;
            };
            write_all(fd, &data[start..i]);
            std::thread::sleep(Duration::from_millis(250));
            self.pump_output(&mut buf);
            if self.agent == Agent::Claude && agents_panel_open(&self.screen_text()) {
                write_all(fd, b"\x1b");
                return;
            }
            write_all(fd, enter);
            i += enter.len();
            start = i;
        }
        write_all(fd, &data[start..]);
    }

    fn draw_sleep_screen(&self) {
        let title = &self.status.title;
        let mut s = String::new();
        // Undo the modes claude left on: kitty keyboard, bracketed paste,
        // mouse reporting, alternate screen; then show the cursor and clear.
        s.push_str(RESET_MODES);
        s.push_str("\x1b[2J\x1b[H");
        s.push_str(&format!("\x1b]0;💤 {title}\x07"));
        let since = chrono_like(self.status.since);
        let freed = if self.status.freed_kb > 0 { format!(" · freed {} MB", self.status.freed_kb / 1024) } else { String::new() };
        let ws = winsize();
        let cols = ws.ws_col as usize;
        let mut lines = vec![
            String::new(),
            format!("  💤  hibernated — {title}"),
            String::new(),
            where_line(&self.status.cwd, self.branch.as_deref(), cols),
            format!("  session {}", self.status.session_id.as_deref().unwrap_or("?")),
            format!("  asleep since {since}{freed}"),
            self.compacted_at.map(|t| format!("  compacted at {}, before the prompt cache expired", chrono_like(t))).unwrap_or_default(),
            String::new(),
        ];
        if let Some(d) = self.draft.as_deref() {
            lines.push("  unsent draft, back in the prompt on wake:".to_string());
            lines.extend(draft::preview(d, cols, 8));
            lines.push(String::new());
        }
        let mut lines: Vec<String> = lines.into_iter().map(|l| l.chars().take(cols).collect()).collect();
        // The summary takes the rows that are left; its lines come cut to
        // the width already (and carry a style, which a cut would break).
        let footer = if self.notice.is_some() { 5 } else { 3 };
        let room = (ws.ws_row as usize).saturating_sub(lines.len() + footer);
        if let Some(text) = &self.summary.text {
            let summary = summary::lines(text, cols, room);
            if !summary.is_empty() {
                lines.extend(summary);
                lines.push(String::new());
            }
        } else {
            // No summary (yet): where the conversation stood, in its own words.
            let mut room = room;
            if self.summary.pending {
                lines.push("  \x1b[2msummarizing the conversation…\x1b[0m".to_string());
                lines.push(String::new());
                room = room.saturating_sub(2);
            } else if let Some(why) = &self.summary.warn {
                lines.push(format!("  \x1b[2mno summary: {}\x1b[0m", why.chars().take(cols.saturating_sub(18)).collect::<String>()));
                lines.push(String::new());
                room = room.saturating_sub(2);
            }
            if let Some((asked, answered)) = &self.last_exchange
                && room >= 4
            {
                let width = cols.saturating_sub(6);
                let asked = summary::wrap(asked, width, 3.min(room / 3));
                let answered = summary::wrap(answered, width, room.saturating_sub(asked.len() + 1));
                for (i, l) in asked.iter().enumerate() {
                    lines.push(format!("  \x1b[2m{} {l}\x1b[0m", if i == 0 { "❯" } else { " " }));
                }
                for (i, l) in answered.iter().enumerate() {
                    lines.push(format!("  {} {l}", if i == 0 { "⏺" } else { " " }));
                }
                lines.push(String::new());
            }
        }
        if let Some(notice) = &self.notice {
            lines.extend(summary::wrap(notice, cols.saturating_sub(4), 2).into_iter().map(|l| format!("  \x1b[1m{l}\x1b[0m")));
            lines.push(String::new());
        }
        lines.push("  press any key to resume \x1b[2m· ctrl+c for the shell\x1b[0m".to_string());
        for line in lines {
            s.push_str(&line);
            s.push_str("\r\n");
        }
        out(s.as_bytes());
    }

    /// Shown while claude resumes, with what has been typed so far so the
    /// keys visibly land somewhere.
    ///
    /// Herdr reads Claude's state off the screen: a braille spinner title
    /// and a `✻ …` status line count as working, so `herdr agent prompt
    /// --wait` sees activity while the session resumes.
    fn draw_waking_screen(&self) {
        let cols = winsize().ws_col as usize;
        let held = self.waking.as_ref().map(|w| typed_preview(&w.held_input)).unwrap_or_default();
        let mut s = format!("\x1b]0;⠂ {}\x07\x1b[2J\x1b[H\r\n✻ Resuming session…\r\n", self.status.title);
        if !held.is_empty() {
            // Keep the end of long input in view.
            let room = cols.saturating_sub(4).max(1);
            let skip = held.chars().count().saturating_sub(room);
            s.push_str("\r\n\x1b[2m❯ ");
            s.extend(held.chars().skip(skip));
            s.push_str("\x1b[0m\r\n");
        }
        out(s.as_bytes());
    }

    fn wake(&mut self, held_input: Vec<u8>) {
        let Some(id) = self.status.session_id.clone() else { return };
        if self.agent == Agent::Pi && self.pi_resume.is_none() {
            return;
        }
        log(&format!("wake input {:?}", String::from_utf8_lossy(&held_input)));
        self.stop_compacting();
        // Open in another terminal meanwhile: two claudes writing one
        // conversation would garble it. Stay asleep and say where it is.
        let elsewhere = match self.agent {
            Agent::Claude => crate::state::session_open_interactively(&id),
            Agent::Codex => codex::log_of(&id).and_then(|log| codex::opened_by(&log)),
            Agent::Pi => None,
        };
        if let Some(pid) = elsewhere {
            self.notice = Some(format!(
                "this conversation is open in another terminal ({}, pid {pid}); close it there to wake it here",
                self.agent.name()
            ));
            self.draw_sleep_screen();
            return;
        }
        journal("wake", serde_json::json!({
            "pid": self.me,
            "session": id,
            "by": if held_input.is_empty() { "command" } else { "key" },
            "asleep_secs": (now() - self.status.since).max(0.0).round(),
        }));
        self.notice = None;
        self.compact_plan = None;
        self.asleep = false;
        self.status.asleep = false;
        self.status.freed_kb = 0;
        self.status.slept_for = None;
        self.status.waking = true;
        self.summary = summary::Summary::default();
        let hooks = self.hooks();
        let starts_before = hooks.session_starts;
        let (argv, cwd) = match self.agent {
            Agent::Claude => {
                let mut argv = args::for_resume(&self.args, self.resume_mode.as_deref(), &hooks.added_dirs);
                argv.push("--resume".into());
                argv.push(id);
                (argv, None)
            }
            Agent::Codex => {
                // `codex resume` takes the options `codex` does.
                let mut argv = vec!["resume".to_string()];
                argv.extend(codex::resume_args(&self.args, &self.cwd));
                argv.push(id);
                self.codex_log = None;
                (argv, self.codex_cwd.clone())
            }
            Agent::Pi => {
                let Some((file, cwd)) = self.pi_resume.clone() else { return };
                // The next session_start in it is the resumed pi's.
                let _ = std::fs::remove_file(PiState::path(self.me));
                let mut argv = pi::resume_args(&self.args);
                argv.push("--session".into());
                argv.push(file);
                (argv, Some(cwd))
            }
        };
        match &self.draft {
            Some(d) => draft::write_in(self.me, d),
            None => {
                let _ = std::fs::remove_file(draft::in_path(self.me));
            }
        }
        log(&format!("resume with {argv:?}"));
        self.waking = Some(Waking { since: Instant::now(), starts_before, held_input, output: vec![], revealed: false });
        self.draw_waking_screen();
        if self.agent != Agent::Pi {
            herdr::mark_waking();
        }
        if let Err(e) = self.spawn(&argv, cwd.as_deref()) {
            herdr::mark_still_asleep();
            self.waking = None;
            out(format!("\r\nelectric-sheep: could not resume: {e:#}\r\n").as_bytes());
            self.asleep = true;
            self.status.asleep = true;
            self.status.waking = false;
            self.status.save();
            return;
        }
        self.status.since = now();
        self.status.save();
    }
}

/// Claude's agents panel, open for a new task: typing there and pressing
/// Enter starts a background agent rather than sending a prompt.
fn agents_panel_open(screen: &str) -> bool {
    let s = screen.to_lowercase();
    s.contains("describe a task for a new session") || (s.contains("enter to return") && s.contains("space to reply"))
}

/// Held keystrokes as text for the resume screen: printable characters,
/// Enter as ⏎, backspace applied, escape sequences (arrows and the like) dropped.
fn typed_preview(data: &[u8]) -> String {
    let mut out = String::new();
    let text = String::from_utf8_lossy(data);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // A CSI or SS3 sequence runs to its final letter or `~`.
                let mut seq = String::new();
                if let Some(intro) = chars.next() {
                    seq.push(intro);
                    if matches!(intro, '[' | 'O') {
                        for n in chars.by_ref() {
                            seq.push(n);
                            if n.is_ascii_alphabetic() || n == '~' {
                                break;
                            }
                        }
                    }
                }
                if seq == "[13u" || seq == "[13;1u" {
                    out.push_str(" ⏎ ");
                }
            }
            '\r' | '\n' => out.push_str(" ⏎ "),
            '\x7f' | '\x08' => {
                out.pop();
            }
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out.trim_end().to_string()
}

pub(crate) fn log(msg: &str) {
    if let Some(path) = std::env::var_os("ELECTRIC_SHEEP_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{:.3} {msg}", now());
        }
    }
}

/// Ctrl+C as a terminal sends it: ETX, or kitty-protocol CSI 99;5 u.
const CTRL_C: &[&[u8]] = &[b"\x03", b"\x1b[99;5u"];

/// The folder and its branch on one line of `cols`: a long path loses its
/// start, not the branch.
fn where_line(cwd: &str, branch: Option<&str>, cols: usize) -> String {
    let branch = branch.map(|b| format!(" · {b}")).unwrap_or_default();
    let folder = tilde(cwd);
    let room = cols.saturating_sub(4 + branch.chars().count()).max(8);
    let len = folder.chars().count();
    let folder = if len > room { format!("…{}", folder.chars().skip(len - (room - 1)).collect::<String>()) } else { folder };
    format!("  {folder}{branch}")
}

/// A path with the home folder as `~`.
fn tilde(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path == home => "~".into(),
        Ok(home) if !home.is_empty() && path.starts_with(&format!("{home}/")) => format!("~{}", &path[home.len()..]),
        _ => path.to_string(),
    }
}

/// Enter as a terminal sends it: CR, or kitty-protocol CSI 13 u.
const ENTERS: &[&[u8]] = &[b"\r", b"\x1b[13u", b"\x1b[13;1u"];

/// Local "Oct 23 14:05" without pulling in a date crate.
fn chrono_like(ts: f64) -> String {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let mut buf = [0u8; 32];
    let fmt = c"%b %d %H:%M";
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut _, buf.len(), fmt.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_reports_are_not_keystrokes() {
        assert!(without_terminal_reports(b"\x1b[I").is_empty());
        assert!(without_terminal_reports(b"\x1b[O\x1b[I").is_empty());
        assert_eq!(without_terminal_reports(b"\x1b[Ifix"), b"fix");
        assert_eq!(without_terminal_reports(b"\x1b[A"), b"\x1b[A"); // arrow keys still wake
    }

    #[test]
    fn a_long_folder_keeps_its_end_and_the_branch() {
        assert_eq!(where_line("/work/app", Some("main"), 80), "  /work/app · main");
        assert_eq!(where_line("/work/app", None, 80), "  /work/app");
        let line = where_line("/a/very/long/path/to/the/project/folder", Some("fix/login"), 30);
        assert!(line.ends_with("folder · fix/login"), "{line}");
        assert!(line.starts_with("  …"));
        assert!(line.chars().count() <= 30);
    }

    #[test]
    fn previews_typed_input() {
        assert_eq!(typed_preview(b"fix the testx\x7f\r"), "fix the test ⏎");
        assert_eq!(typed_preview(b"hi\x1b[Dthere\x1b[13u"), "hithere ⏎");
        assert_eq!(typed_preview(b"\x1b[A"), "");
    }

    #[test]
    fn detects_the_agents_panel() {
        // As drawn by Claude 2.1.30x when text lands in the panel.
        let panel = "──────\n❯ describe a task for a new session\n──────\n  ⏵⏵ bypass permissions · enter to return · space to reply · ctrl+x to delete · ? for shortcuts";
        assert!(agents_panel_open(panel));
        let prompt = "──────\n❯ fix the redirect\n──────\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 3 agents";
        assert!(!agents_panel_open(prompt));
    }
}
