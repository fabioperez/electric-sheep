//! A short summary of a sleeping conversation, for its sleep screen.
//!
//! Coming back to a session hours later, the title alone rarely says where
//! things stood. When a session falls asleep, a detached
//! `electric-sheep __summarize <id> <real claude> <agent>` reads the end of
//! its transcript and asks Claude (`claude -p` with `summary_model`, no
//! tools, no settings, not saved as a session) what it was about, what was
//! done last and what is open. The sleep screen shows the answer once it is
//! there.
//!
//! What is sent is the end of the conversation, tool output included, up to
//! `MAX_CHARS`. For a Claude session that goes where the conversation
//! already is. For a Codex session it would go to another company, so those
//! are summarized only with `summary_codex = true` (session.rs decides).
//!
//! Files in `<state dir>/summaries/`:
//!   <id>.pending  while it runs (stale after five minutes)
//!   <id>.md       the summary, when it worked
//!   <id>.warn     one line saying why there is none (no usage left, ...)
//! It never holds up the sleep and never fails loudly.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::state::{now, state_dir, transcript_path, write_private};

const TIMEOUT: Duration = Duration::from_secs(180);
/// A `.pending` older than this was left by a run that died.
const PENDING_STALE: Duration = Duration::from_secs(300);
/// How much of the transcript's end is read, and how much text is sent.
const TAIL_BYTES: u64 = 8 << 20;
const MAX_CHARS: usize = 60_000;
pub const MAX_LINES: usize = 25;

fn system_prompt() -> String {
    format!(
        "You summarize a coding agent's conversation so the person can pick it up later. \
Reply in markdown with exactly three sections and nothing else:\n\
## About\nOne short paragraph (1-2 sentences, at most 3 lines): what the whole session is \
about, its goal and the project or PR it concerns. Not the latest steps.\n\
## Last steps\n2-6 bullets: what the agent did most recently and where it stopped \
(results, files, commands, decisions). Most recent last.\n\
## Open points\nBullets: questions waiting for the person, unfinished work, failures, \
next steps the agent proposed. Write 'None.' if nothing is open.\n\
HARD LIMIT: {MAX_LINES} lines in total, headings included, no blank lines; aim for 20. \
Each bullet is ONE line of at most 90 characters: no sub-bullets, no wrapping, \
no lists inside a bullet. Keep only what matters most. \
Be concrete and terse. Same language the person used. No preamble."
    )
}

fn dir() -> PathBuf {
    state_dir().join("summaries")
}

fn file(session_id: &str, ext: &str) -> PathBuf {
    dir().join(format!("{session_id}.{ext}"))
}

fn fresh(path: &Path, within: Duration) -> bool {
    fs::metadata(path).and_then(|m| m.modified()).ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < within)
}

/// What the sleep screen can show for a session right now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub text: Option<String>,
    pub warn: Option<String>,
    pub pending: bool,
}

pub fn read(session_id: &str) -> Summary {
    if !crate::draft::plain_id(session_id) {
        return Summary::default();
    }
    let text = |ext: &str| fs::read_to_string(file(session_id, ext)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let pending = fresh(&file(session_id, "pending"), PENDING_STALE);
    // A summary of an earlier state of the conversation is not shown while
    // the new one is on its way; a warning is about the last attempt only.
    Summary { text: if pending { None } else { text("md") }, warn: if pending { None } else { text("warn") }, pending }
}

/// Start summarizing in the background. The caller keeps the child only to
/// reap it.
/// `agent`: whose conversation it is ("claude" or "codex"), which says
/// where its transcript is. `claude`: the real claude, which writes the
/// summary for either.
pub fn start(exe: &str, session_id: &str, claude: &Path, agent: &str) -> Option<Child> {
    if !crate::draft::plain_id(session_id) {
        return None;
    }
    // Says a summary is coming, from the first draw of the sleep screen.
    write_private(&file(session_id, "pending"), b"queued");
    let mut cmd = Command::new(exe);
    cmd.arg("__summarize").arg(session_id).arg(claude).arg(agent).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        // Its own session: closing the terminal must not stop it half-way.
        cmd.pre_exec(|| {
            nix::unistd::setsid()?;
            Ok(())
        });
    }
    crate::retry::spawn_now(&mut cmd).ok()
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n.saturating_sub(1)).collect::<String>() + "…" }
}

/// Text Claude Code adds around what the person typed.
fn without_wrappers(text: &str) -> String {
    let mut out = text.to_string();
    for tag in ["system_instruction", "system-reminder", "system_reminder"] {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        while let Some(start) = out.find(&open) {
            match out[start..].find(&close) {
                Some(end) => out.replace_range(start..start + end + close.len(), ""),
                None => break,
            }
        }
    }
    out.trim().to_string()
}

const SKIP_PREFIXES: &[&str] = &["<command-", "<local-command", "<task-notification", "<system-reminder", "<bash-", "Caveat:"];

/// The conversation's end as plain text: what the person and the agent
/// said, tool calls, and the start of each tool result. The most recent
/// [`MAX_CHARS`] are kept.
pub fn digest(transcript: &str) -> String {
    let mut out: Vec<String> = vec![];
    for line in transcript.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        if e["isMeta"] == true || e["isSidechain"] == true {
            continue;
        }
        let content = &e["message"]["content"];
        let parts: Vec<Value> = match content {
            Value::String(s) => vec![serde_json::json!({ "type": "text", "text": s })],
            Value::Array(a) => a.clone(),
            _ => continue,
        };
        match e["type"].as_str() {
            Some("user") => {
                for x in &parts {
                    match x["type"].as_str() {
                        Some("text") => {
                            let t = without_wrappers(x["text"].as_str().unwrap_or(""));
                            if !t.is_empty() && !SKIP_PREFIXES.iter().any(|p| t.starts_with(p)) {
                                out.push(format!("PERSON: {}", short(&t, 4000)));
                            }
                        }
                        Some("tool_result") => {
                            let r = match &x["content"] {
                                Value::String(s) => s.clone(),
                                Value::Array(a) => a.iter().filter_map(|y| y["text"].as_str()).collect::<Vec<_>>().join(" "),
                                _ => String::new(),
                            };
                            out.push(format!("  result: {}", short(&r, 400)));
                        }
                        _ => {}
                    }
                }
            }
            Some("assistant") => {
                for x in &parts {
                    match x["type"].as_str() {
                        Some("text") if !x["text"].as_str().unwrap_or("").trim().is_empty() => {
                            out.push(format!("AGENT: {}", short(x["text"].as_str().unwrap_or(""), 4000)));
                        }
                        Some("tool_use") => {
                            out.push(format!("  tool {}: {}", x["name"].as_str().unwrap_or("?"), short(&x["input"].to_string(), 300)));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let text = out.join("\n");
    let skip = text.chars().count().saturating_sub(MAX_CHARS);
    text.chars().skip(skip).collect()
}

/// The last thing the person said and what the agent last answered to it,
/// from a [`digest`]: what to show when there is no summary.
pub fn last_exchange(digest: &str) -> Option<(String, String)> {
    // A message runs from its marker to the next line that starts another
    // entry (messages may hold line breaks of their own).
    let starts_entry = |l: &str| l.starts_with("PERSON: ") || l.starts_with("AGENT: ") || l.starts_with("  tool ") || l.starts_with("  result: ");
    let lines: Vec<&str> = digest.lines().collect();
    let message = |from: usize, marker: &str| -> String {
        let mut text = vec![lines[from].strip_prefix(marker).unwrap_or("")];
        text.extend(lines[from + 1..].iter().take_while(|l| !starts_entry(l)).copied());
        text.join("\n").trim().to_string()
    };
    let asked = lines.iter().rposition(|l| l.starts_with("PERSON: "))?;
    let answered = lines.iter().rposition(|l| l.starts_with("AGENT: ")).filter(|a| *a > asked);
    Some((message(asked, "PERSON: "), answered.map(|a| message(a, "AGENT: ")).unwrap_or_default()))
}

/// The end of a session's conversation, digested, and its transcript.
fn digest_of(session_id: &str, agent: &str) -> Option<(String, PathBuf)> {
    if agent == "codex" {
        let log = crate::codex::log_of(session_id)?;
        Some((crate::codex::digest_of(session_id, TAIL_BYTES)?, log))
    } else {
        let transcript = transcript_path(session_id)?;
        Some((digest(&tail(&transcript)?), transcript))
    }
}

/// The last exchange of a session, read from its transcript.
pub fn last_exchange_of(session_id: &str, agent: &str) -> Option<(String, String)> {
    last_exchange(&digest_of(session_id, agent)?.0)
}

/// Text wrapped at spaces to `width`, at most `max` lines; a cut is marked.
pub fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out: Vec<String> = vec![];
    for para in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let word: String = word.chars().filter(|c| !c.is_control()).collect();
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            // A word longer than the line is cut to it.
            line.extend(word.chars().take(width));
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    if out.len() > max {
        out.truncate(max);
        if let Some(last) = out.last_mut() {
            let keep: String = last.chars().take(width.saturating_sub(2)).collect();
            *last = format!("{keep} …");
        }
    }
    out
}

fn tail(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let from = size.saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![];
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    // Started mid-file: the first line is cut.
    Some(if from > 0 { text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default() } else { text })
}

/// Why there is no summary, in a line.
fn failure(err: &str) -> String {
    let low = err.to_lowercase();
    let out_of_usage = ["usage limit", "hit your limit", "limit reached", "out of usage", "out of extra usage", "credit balance", "quota", "rate limit", "rate-limit", "ratelimit"]
        .iter()
        .any(|w| low.contains(w));
    if out_of_usage {
        "no Claude usage left".into()
    } else {
        format!("summary failed: {}", short(err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output"), 140))
    }
}

/// The reply held to the limit even if the model ran over: the sleep screen
/// shows every line.
fn tidy(reply: &str) -> Option<String> {
    reply.contains("## ").then(|| {
        reply.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).take(MAX_LINES).collect::<Vec<_>>().join("\n") + "\n"
    })
}

/// Ask the model. Ok: its reply; Err: what went wrong, for [`failure`].
fn ask(real: &Path, model: &str, text: &str) -> Result<String, String> {
    let mut cmd = Command::new(real);
    cmd.args(["-p", "--model", model, "--no-session-persistence", "--tools", "", "--strict-mcp-config", "--setting-sources", "", "--disable-slash-commands", "--system-prompt"])
        .arg(system_prompt())
        // Not in a project: nothing of one is loaded.
        .current_dir(state_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Not the terminal's agent: keep Herdr's and the wrapper's own away from it.
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("HERDR_") || k.starts_with("HC_") || k.starts_with("ELECTRIC_SHEEP_") {
            cmd.env_remove(key);
        }
    }
    let mut child = crate::retry::spawn(&mut cmd).map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        // Closed when dropped, which is what tells claude the input is whole.
        let _ = stdin.write_all(format!("The conversation (oldest first, may start mid-way):\n\n{text}\n\nSummarize it now.").as_bytes());
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() >= TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let reply = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !reply.is_empty() {
        Ok(reply)
    } else {
        Err(format!("{}\n{reply}", String::from_utf8_lossy(&out.stderr)).trim().to_string())
    }
}

/// `electric-sheep __summarize <session id> <real claude> [agent]`.
pub fn run(session_id: &str, real: &Path, agent: &str) -> i32 {
    if !crate::draft::plain_id(session_id) {
        return 1;
    }
    let (md, warn, pending) = (file(session_id, "md"), file(session_id, "warn"), file(session_id, "pending"));
    let done = |code: i32| {
        let _ = fs::remove_file(&pending);
        code
    };
    let Some((text, transcript)) = digest_of(session_id, agent) else { return done(0) };
    // The most recent part, as much as is sent.
    let skip = text.chars().count().saturating_sub(MAX_CHARS);
    let text: String = text.chars().skip(skip).collect();
    // Already summarized since the conversation last changed.
    let changed = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    if let (Some(summary), Some(conversation)) = (changed(&md), changed(&transcript))
        && summary >= conversation
    {
        return done(0);
    }
    // Another run's, and fresh: it is on it. Ours says "queued".
    if fresh(&pending, PENDING_STALE) && fs::read_to_string(&pending).is_ok_and(|s| s.trim() != "queued") {
        return 0;
    }
    write_private(&pending, format!("{:.0}", now()).as_bytes());
    if text.trim().is_empty() {
        return done(0);
    }
    let model = crate::state::Config::load().summary_model;
    match ask(real, &model, &text).and_then(|reply| tidy(&reply).ok_or(reply)) {
        Ok(summary) => {
            write_private(&md, summary.as_bytes());
            let _ = fs::remove_file(&warn);
        }
        Err(err) => write_private(&warn, format!("{}\n", failure(&err)).as_bytes()),
    }
    done(0)
}

/// The summary for the sleep screen: headings without their `##`, text and
/// bullets wrapped to the width (a bullet's next lines indented under it),
/// at most `max` lines.
pub fn lines(md: &str, cols: usize, max: usize) -> Vec<String> {
    let width = cols.saturating_sub(4).max(8);
    let mut out: Vec<String> = vec![];
    for l in md.lines().filter(|l| !l.trim().is_empty()) {
        let clean: String = l.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let text = clean.trim();
        if let Some(heading) = text.strip_prefix("## ") {
            out.push(format!("  \x1b[1m{}\x1b[0m", heading.trim().chars().take(width).collect::<String>()));
        } else if let Some(item) = text.strip_prefix("- ") {
            for (i, part) in wrap(item, width.saturating_sub(2), usize::MAX).into_iter().enumerate() {
                out.push(format!("  {} {part}", if i == 0 { "-" } else { " " }));
            }
        } else {
            out.extend(wrap(text, width, usize::MAX).into_iter().map(|part| format!("  {part}")));
        }
    }
    if out.len() > max {
        let hidden = out.len() - max.saturating_sub(1);
        out.truncate(max.saturating_sub(1));
        if max > 0 {
            out.push(format!("  … {hidden} more lines"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_a_transcript() {
        let t = [
            r#"{"type":"user","message":{"content":"<system-reminder>ignore me</system-reminder>Fix the flaky test"}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"meta noise"}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/model</command-name>"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking at it."},{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"1 failed"}]}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub-agent chatter"}]}}"#,
            r#"{"type":"permission-mode","permissionMode":"plan"}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(
            digest(&t),
            "PERSON: Fix the flaky test\nAGENT: Looking at it.\n  tool Bash: {\"command\":\"cargo test\"}\n  result: 1 failed"
        );
    }

    #[test]
    fn keeps_the_end_of_a_long_conversation() {
        let line = |i: usize| format!(r#"{{"type":"user","message":{{"content":"message number {i} {}"}}}}"#, "x".repeat(900));
        let t: String = (0..200).map(line).collect::<Vec<_>>().join("\n");
        let d = digest(&t);
        assert_eq!(d.chars().count(), MAX_CHARS);
        assert!(d.contains("message number 199"));
        assert!(!d.contains("message number 0 "));
    }

    #[test]
    fn finds_the_last_exchange() {
        let d = "PERSON: first question\nAGENT: first answer\nPERSON: second question\nwith a second line\n  tool Bash: {}\n  result: ok\nAGENT: working on it\nAGENT: done:\n- item";
        assert_eq!(last_exchange(d), Some(("second question\nwith a second line".into(), "done:\n- item".into())));
        // Asked, not answered yet: the answer to an earlier question is not shown as this one's.
        assert_eq!(last_exchange("PERSON: a\nAGENT: b\nPERSON: c"), Some(("c".into(), String::new())));
        assert_eq!(last_exchange("AGENT: only the agent spoke"), None);
    }

    #[test]
    fn wraps_text_to_the_width() {
        assert_eq!(wrap("one two three four", 9, 5), vec!["one two", "three", "four"]);
        assert_eq!(wrap("a\n\nb", 20, 5), vec!["a", "b"]);
        assert_eq!(wrap("one two three four five six", 9, 2), vec!["one two", "three …"]);
        assert_eq!(wrap("abcdefghijklmnop", 8, 3), vec!["abcdefgh"]);
        assert!(wrap("", 20, 3).is_empty());
    }

    #[test]
    fn strips_wrappers_even_when_unclosed() {
        assert_eq!(without_wrappers("a<system-reminder>x</system-reminder>b<system_instruction>y</system_instruction>c"), "abc");
        assert_eq!(without_wrappers("keep <system-reminder>never closed"), "keep <system-reminder>never closed");
    }

    #[test]
    fn names_the_failure() {
        assert_eq!(failure("Error: You've hit your limit · resets 3pm"), "no Claude usage left");
        assert_eq!(failure("\nboom: bad flag\nmore"), "summary failed: boom: bad flag");
        assert_eq!(failure(""), "summary failed: no output");
    }

    #[test]
    fn holds_a_reply_to_the_limit() {
        assert!(tidy("no sections here").is_none());
        let long = format!("## About\n\nx\n## Last steps\n{}", "- step\n".repeat(60));
        let tidied = tidy(&long).unwrap();
        assert_eq!(tidied.lines().count(), MAX_LINES);
        assert!(!tidied.contains("\n\n"));
    }

    #[test]
    fn lays_out_the_sleep_screen_lines() {
        let md = "## About\nFixing the flaky auth test in the api repo.\n## Open points\n- None.\n";
        let l = lines(md, 80, 10);
        assert_eq!(l, vec!["  \x1b[1mAbout\x1b[0m", "  Fixing the flaky auth test in the api repo.", "  \x1b[1mOpen points\x1b[0m", "  - None."]);
        // Narrow: wrapped, a bullet's next lines under its text.
        assert_eq!(lines("- one two three four", 14, 5), vec!["  - one two", "    three", "    four"]);
        assert_eq!(lines("one two three four five", 14, 5), vec!["  one two", "  three four", "  five"]);
        // Short on rows: the rest is counted.
        assert_eq!(lines("a\nb\nc\nd", 80, 2), vec!["  a", "  … 3 more lines"]);
        assert!(lines(md, 80, 0).is_empty());
    }
}
