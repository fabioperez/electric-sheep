//! The sleep screen: what a sleeping terminal shows, so the person knows
//! which conversation is in there before waking it.
//!
//!   💤 Fix flaky auth test
//!   api  ·  fix-auth-test  ·  asleep 2 h  ·  freed 312 MB  ·  36c15390
//!   ─────────────────────────────────────────────────────────────────
//!
//!   ❯ the last thing the person said
//!
//!   ⏺ Summary (Sonnet)
//!     About
//!     …
//!   ─────────────────────────────────────────────────────────────────
//!   Any key wakes it up  ·  ^C shell
//!
//! A header (title; folder, branch, time asleep, memory freed), the person's
//! last message, then the summary (summary.rs) or, without one, the agent's
//! last answer; light markdown is rendered. Everything is laid out to the
//! terminal's size here, as plain lines, so it can be tested.

use std::sync::LazyLock;

use regex::Regex;
use unicode_width::UnicodeWidthChar;

use crate::summary::Summary;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
/// Cyan, like Claude Code's inline code.
const CODE: &str = "\x1b[36m";
/// Claude's orange, for the ⏺ marker and headings.
const ACCENT: &str = "\x1b[38;5;173m";
const WARN: &str = "\x1b[33m";
const PAD: &str = "  ";
/// Under a ❯ or ⏺ marker.
const INDENT: &str = "    ";
/// Text is not laid out wider than this, however wide the terminal.
const MAX_WIDTH: usize = 100;

static CTRL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|[\x00-\x08\x0b-\x1f\x7f-\u{9f}]").unwrap());
static INLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*.+?\*\*|__.+?__|`[^`]+`|\*[^*\s][^*]*?\*").unwrap());
static TABLE_RULE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\|?\s*:?-{3,}").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}\s+(.*)").unwrap());
static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([-*+]|\d+[.)])\s+(.*)").unwrap());

/// What a sleeping session has to show.
pub struct View<'a> {
    pub title: &'a str,
    pub cwd: &'a str,
    pub branch: Option<&'a str>,
    /// Seconds asleep.
    pub asleep_secs: f64,
    pub freed_kb: u64,
    pub session_id: Option<&'a str>,
    /// When it was compacted while asleep, as a time to show.
    pub compacted: Option<String>,
    pub draft: Option<&'a str>,
    pub summary: &'a Summary,
    pub summary_model: &'a str,
    /// The last thing the person said, and the agent's answer.
    pub last_exchange: Option<&'a (String, String)>,
    /// Why it did not wake (open in another terminal).
    pub notice: Option<&'a str>,
}

/// Text without escape sequences and control characters (tabs and line
/// breaks stay).
fn clean(s: &str) -> String {
    CTRL.replace_all(s, "").trim().to_string()
}

/// Terminal columns a plain string takes.
fn cells(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// A plain string cut to `width` columns, with … when it was longer.
fn cut(s: &str, width: usize) -> String {
    if cells(s) <= width {
        return s.to_string();
    }
    let (mut out, mut n) = (String::new(), 0);
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if n + w + 1 > width {
            break;
        }
        out.push(c);
        n += w;
    }
    out + "…"
}

/// How long ago, in the fewest words: "just now", "12 min", "3 h", "2 d".
pub fn ago(secs: f64) -> String {
    let m = (secs.max(0.0) / 60.0) as u64;
    match m {
        0 => "just now".into(),
        1..60 => format!("{m} min"),
        60..1440 => format!("{} h", m / 60),
        _ => format!("{} d", m / 1440),
    }
}

/// "Sonnet" for `claude-sonnet-5-5`; any other model by its own name.
fn model_name(model: &str) -> String {
    ["Sonnet", "Haiku", "Opus", "Fable"]
        .into_iter()
        .find(|n| model.to_lowercase().contains(&n.to_lowercase()))
        .map_or_else(|| model.to_string(), String::from)
}

// ---------------------------------------------------------------- light markdown

/// A piece of text and the style it is shown in.
type Piece = (String, String);

/// One line of markdown as styled pieces: **bold** (may hold `code`),
/// `code`, *italic*.
fn segments(text: &str, base: &str, out: &mut Vec<Piece>) {
    let mut at = 0;
    for m in INLINE.find_iter(text) {
        if m.start() > at {
            out.push((text[at..m.start()].to_string(), base.to_string()));
        }
        let part = m.as_str();
        let inner = |n: usize| &part[n..part.len() - n];
        if (part.starts_with("**") || part.starts_with("__")) && part.len() > 4 {
            segments(inner(2), &format!("{base}{BOLD}"), out);
        } else if part.starts_with('`') && part.len() > 2 {
            out.push((inner(1).to_string(), format!("{base}{CODE}")));
        } else if part.starts_with('*') && part.len() > 2 {
            out.push((inner(1).to_string(), format!("{base}{ITALIC}")));
        } else {
            out.push((part.to_string(), base.to_string()));
        }
        at = m.end();
    }
    if at < text.len() {
        out.push((text[at..].to_string(), base.to_string()));
    }
}

/// Words to wrap: each a list of styled pieces, split at spaces only, so
/// `code`), or **bold**: stays one word.
fn words(text: &str, base: &str) -> Vec<Vec<Piece>> {
    let mut segs = vec![];
    segments(text, base, &mut segs);
    let (mut out, mut word): (Vec<Vec<Piece>>, Vec<Piece>) = (vec![], vec![]);
    for (seg, style) in segs {
        let mut piece = String::new();
        for c in seg.chars() {
            if !c.is_whitespace() {
                piece.push(c);
                continue;
            }
            if !piece.is_empty() {
                word.push((std::mem::take(&mut piece), style.clone()));
            }
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
        }
        if !piece.is_empty() {
            word.push((piece, style));
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Words wrapped to `width`; `first` and `rest` are the plain prefixes of
/// the first line and of the ones after it.
fn wrap(words: &[Vec<Piece>], width: usize, first: &str, rest: &str) -> Vec<String> {
    let (mut lines, mut line, mut n, mut start) = (vec![], first.to_string(), cells(first), true);
    for word in words {
        let len: usize = word.iter().map(|(t, _)| cells(t)).sum();
        let mut gap = usize::from(!start);
        if n + gap + len > width && !start {
            lines.push(std::mem::replace(&mut line, rest.to_string()) + RESET);
            (n, gap) = (cells(rest), 0);
        }
        line.push_str(&" ".repeat(gap));
        n += gap;
        for (text, style) in word {
            // One very long word (a path): cut it.
            let text = if cells(text) > width.saturating_sub(n) { cut(text, width.saturating_sub(n).max(2)) } else { text.clone() };
            n += cells(&text);
            if style.is_empty() {
                line.push_str(&text);
            } else {
                line.push_str(&format!("{style}{text}{RESET}"));
            }
        }
        start = false;
    }
    lines.push(line + RESET);
    lines
}

/// Markdown-ish text as terminal lines, each starting with `indent`.
fn render(text: &str, width: usize, indent: &str, base: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut in_code = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
        } else if in_code {
            out.push(format!("{indent}{CODE}{}{RESET}", cut(line, width.saturating_sub(cells(indent)))));
        } else if trimmed.is_empty() {
            if out.last().is_some_and(|l| !l.trim().is_empty()) {
                out.push(String::new());
            }
        } else if TABLE_RULE.is_match(line) {
            // The row of dashes under a table's header.
        } else if trimmed.starts_with('|') {
            // A table row: its cells, with a thin bar between them.
            let mut row = vec![];
            for (i, cell) in trimmed.trim_matches('|').split('|').enumerate() {
                if i > 0 {
                    row.push(vec![("│".to_string(), DIM.to_string())]);
                }
                row.extend(words(cell.trim(), base));
            }
            out.extend(wrap(&row, width, indent, indent));
        } else if let Some(h) = HEADING.captures(line) {
            // Bold alone is faint in some terminal fonts: the accent color too.
            out.extend(wrap(&words(&h[1], &format!("{base}{BOLD}{ACCENT}")), width, indent, indent));
        } else if let Some(item) = ITEM.captures(line) {
            let depth = (item[1].len() / 2).min(3);
            let mark = if matches!(&item[2], "-" | "*" | "+") { "•" } else { &item[2] };
            let first = format!("{indent}{}{mark} ", "  ".repeat(depth));
            out.extend(wrap(&words(&item[3], base), width, &first, &" ".repeat(cells(&first))));
        } else {
            out.extend(wrap(&words(trimmed, base), width, indent, indent));
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out
}

/// At most `n` lines, the last one saying how many were left out.
fn clip(mut lines: Vec<String>, n: usize, indent: &str) -> Vec<String> {
    let n = n.max(1);
    if lines.len() > n {
        let more = lines.len() - (n - 1);
        lines.truncate(n - 1);
        lines.push(format!("{indent}{DIM}… {more} more line{}{RESET}", if more == 1 { "" } else { "s" }));
    }
    lines
}

/// `lines` with its first one starting at a marker (❯, ⏺) instead of the indent.
fn marked(mut lines: Vec<String>, marker: &str) -> Vec<String> {
    if let Some(rest) = lines.first().and_then(|l| l.strip_prefix(INDENT)) {
        lines[0] = format!("{PAD}{marker} {rest}");
    }
    lines
}

// ---------------------------------------------------------------- the screen

/// The sleep screen as lines, for a terminal of `cols` by `rows`: never more
/// than `rows - 1` of them where the terminal is tall enough for the frame.
pub fn lines(v: &View, cols: usize, rows: usize) -> Vec<String> {
    let width = cols.saturating_sub(2 * PAD.len()).clamp(20, MAX_WIDTH);
    let rule = format!("{PAD}{DIM}{}{RESET}", "─".repeat(width));

    let title = clean(v.title);
    let title = if title.is_empty() { "Sleeping session" } else { &title };
    let folder = v.cwd.trim_end_matches('/').rsplit('/').next().filter(|f| !f.is_empty()).unwrap_or(v.cwd);
    let mut meta = vec![folder.to_string()];
    meta.extend(v.branch.filter(|b| !b.is_empty()).map(String::from));
    meta.push(match ago(v.asleep_secs).as_str() {
        "just now" => "asleep just now".to_string(),
        t => format!("asleep {t}"),
    });
    if v.freed_kb > 0 {
        meta.push(format!("freed {} MB", v.freed_kb / 1024));
    }
    meta.extend(v.compacted.as_ref().map(|at| format!("compacted {at}")));
    // Enough of the id to name the session to `wake`, `sleep` and `hold`.
    meta.extend(v.session_id.map(|id| id.chars().take(8).collect::<String>()));

    let mut head = vec![
        String::new(),
        format!("{PAD}{BOLD}💤 {}{RESET}", cut(title, width.saturating_sub(3))),
        format!("{PAD}{DIM}{}{RESET}", cut(&meta.join("  ·  "), width)),
        rule.clone(),
        String::new(),
    ];
    if let Some(draft) = v.draft {
        head.push(format!("{PAD}{DIM}✎ Unsent draft, back in the prompt on wake{RESET}"));
        head.extend(crate::draft::preview(draft, width + 2 * PAD.len(), 8));
        head.push(String::new());
    }

    let mut foot = vec![String::new(), rule];
    if let Some(notice) = v.notice {
        foot.extend(clip(render(&format!("⚠ {}", clean(notice)), width, PAD, &format!("{BOLD}{WARN}")), 3, PAD));
    }
    let hint = if width >= 72 { "Any key wakes it up  ·  what you type lands in the prompt  ·  ^C shell" } else { "Any key wakes it up  ·  ^C shell" };
    foot.push(format!("{PAD}{DIM}{}{RESET}", cut(hint, width)));

    // One row stays free for the cursor under the last line.
    let room = rows.saturating_sub(head.len() + foot.len() + 1);
    let (you, agent) = v.last_exchange.map(|(you, agent)| (clean(you), clean(agent))).unwrap_or_default();
    // A summary still being rewritten says nothing yet.
    let summary: Option<Vec<String>> = v.summary.text.as_deref().filter(|_| !v.summary.pending).map(|md| {
        let mut l = vec![format!("{PAD}{ACCENT}⏺{RESET} {DIM}Summary ({}){RESET}", model_name(v.summary_model))];
        l.extend(render(&clean(md), width, INDENT, ""));
        l
    });

    let mut body: Vec<String> = vec![];
    if !you.is_empty() {
        // The person's last message gets what the summary leaves, one line
        // at least and four at most.
        let keep = match &summary {
            Some(s) => room.saturating_sub(s.len() + 1).clamp(1, 4),
            None => (room / 4).clamp(1, 4),
        };
        let mut said = marked(render(&you, width, INDENT, DIM), &format!("{DIM}❯{RESET}"));
        if said.len() > 1 && keep == 1 {
            // Its first line, marked as cut: never just "… N more lines".
            said.truncate(1);
            said[0].push_str(&format!(" {DIM}…{RESET}"));
        }
        body.extend(clip(said, keep, INDENT));
        body.push(String::new());
    }
    match summary {
        Some(s) => body.extend(clip(s, room.saturating_sub(body.len()).max(3), INDENT)),
        None => {
            if v.summary.pending {
                body.push(format!("{PAD}{DIM}⏳ Summarizing the last steps and open points…{RESET}"));
                body.push(String::new());
            } else if let Some(why) = &v.summary.warn {
                body.push(format!("{PAD}{WARN}⚠ No summary: {}{RESET}", cut(&clean(why), width.saturating_sub(14))));
                body.push(String::new());
            }
            if !agent.is_empty() {
                let said = marked(render(&agent, width, INDENT, ""), &format!("{ACCENT}⏺{RESET}"));
                body.extend(clip(said, room.saturating_sub(body.len()).max(3), INDENT));
            }
        }
    }
    while body.last().is_some_and(|l| l.trim().is_empty()) {
        body.pop();
    }
    if body.is_empty() {
        body.push(format!("{PAD}{DIM}No messages yet.{RESET}"));
    }
    // A terminal too short for all of it loses the end of the body, not the footer.
    body.truncate(room.max(1));

    [head, body, foot].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as it reads, without its styles.
    fn plain(line: &str) -> String {
        CTRL.replace_all(line, "").to_string()
    }

    fn view<'a>(summary: &'a Summary, last: Option<&'a (String, String)>) -> View<'a> {
        View {
            title: "Fix flaky auth test",
            cwd: "/Users/me/dev/api",
            branch: Some("fix-auth-test"),
            asleep_secs: 2.0 * 3600.0 + 300.0,
            freed_kb: 312 * 1024,
            session_id: Some("36c15390-577f-4ced-97db-20dfc9db7735"),
            compacted: None,
            draft: None,
            summary,
            summary_model: "claude-sonnet-5-5",
            last_exchange: last,
            notice: None,
        }
    }

    #[test]
    fn says_how_long_ago() {
        assert_eq!(ago(20.0), "just now");
        assert_eq!(ago(12.0 * 60.0), "12 min");
        assert_eq!(ago(3.5 * 3600.0), "3 h");
        assert_eq!(ago(50.0 * 3600.0), "2 d");
        assert_eq!(ago(-5.0), "just now");
    }

    #[test]
    fn names_the_model() {
        assert_eq!(model_name("claude-sonnet-5-5"), "Sonnet");
        assert_eq!(model_name("claude-haiku-5-5"), "Haiku");
        assert_eq!(model_name("my-own-model"), "my-own-model");
    }

    #[test]
    fn cuts_by_columns_not_characters() {
        assert_eq!(cut("abcdef", 6), "abcdef");
        assert_eq!(cut("abcdefg", 6), "abcde…");
        // Wide characters take two columns each.
        assert_eq!(cells("日本語"), 6);
        assert_eq!(cut("日本語です", 6), "日本…");
    }

    #[test]
    fn renders_light_markdown() {
        let l = render("## Last steps\n- Ran `cargo test`, **all** green\n  - nested *item*\n1. first", 60, INDENT, "");
        assert_eq!(l.iter().map(|l| plain(l)).collect::<Vec<_>>(), vec![
            "    Last steps",
            "    • Ran cargo test, all green",
            "      • nested item",
            "    1. first",
        ]);
        assert!(l[0].contains(BOLD) && l[0].contains(ACCENT));
        assert!(l[1].contains(&format!("{CODE}cargo{RESET}")) && l[1].contains(&format!("{BOLD}all{RESET}")));
        assert!(l[2].contains(&format!("{ITALIC}item{RESET}")));
    }

    #[test]
    fn wraps_under_the_bullet_and_keeps_code_whole() {
        let l: Vec<String> = render("- one two three four five", 16, INDENT, "").iter().map(|l| plain(l)).collect();
        assert_eq!(l, vec!["    • one two", "      three four", "      five"]);
        // A code block is shown as written, cut to the width.
        let l: Vec<String> = render("```sh\ncargo test --all-targets --verbose\n```\nafter", 20, INDENT, "").iter().map(|l| plain(l)).collect();
        assert_eq!(l, vec!["    cargo test --al…", "    after"]);
        // A table: its header's dashes are dropped, cells get a thin bar.
        let l: Vec<String> = render("| a | b |\n|---|---|\n| 1 | 2 |", 40, INDENT, "").iter().map(|l| plain(l)).collect();
        assert_eq!(l, vec!["    a │ b", "    1 │ 2"]);
    }

    #[test]
    fn clips_and_counts_what_is_left_out() {
        let l: Vec<String> = (1..=5).map(|i| format!("line {i}")).collect();
        assert_eq!(clip(l.clone(), 5, "").len(), 5);
        let c = clip(l, 3, "");
        assert_eq!(c.iter().map(|l| plain(l)).collect::<Vec<_>>(), vec!["line 1", "line 2", "… 3 more lines"]);
    }

    #[test]
    fn lays_out_the_summary_under_the_last_message() {
        let summary = Summary {
            text: Some("## About\nFixing the flaky auth test.\n## Open points\n- The refresh path still races\n".into()),
            ..Summary::default()
        };
        let last = ("can you pin the clock?".to_string(), "Pinned it.".to_string());
        let l: Vec<String> = lines(&view(&summary, Some(&last)), 80, 40).iter().map(|l| plain(l)).collect();
        let rule = format!("  {}", "─".repeat(76));
        assert_eq!(l, vec![
            "",
            "  💤 Fix flaky auth test",
            "  api  ·  fix-auth-test  ·  asleep 2 h  ·  freed 312 MB  ·  36c15390",
            rule.as_str(),
            "",
            "  ❯ can you pin the clock?",
            "",
            "  ⏺ Summary (Sonnet)",
            "    About",
            "    Fixing the flaky auth test.",
            "    Open points",
            "    • The refresh path still races",
            "",
            rule.as_str(),
            "  Any key wakes it up  ·  what you type lands in the prompt  ·  ^C shell",
        ]);
    }

    #[test]
    fn shows_the_last_answer_while_there_is_no_summary() {
        let last = ("fix it".to_string(), "Done:\n- pinned the clock".to_string());
        let pending = Summary { pending: true, ..Summary::default() };
        let l: Vec<String> = lines(&view(&pending, Some(&last)), 80, 40).iter().map(|l| plain(l)).collect();
        assert_eq!(&l[5..10], ["  ❯ fix it", "", "  ⏳ Summarizing the last steps and open points…", "", "  ⏺ Done:"]);
        assert_eq!(l[10], "    • pinned the clock");
        let failed = Summary { warn: Some("no Claude usage left".into()), ..Summary::default() };
        let l: Vec<String> = lines(&view(&failed, Some(&last)), 80, 40).iter().map(|l| plain(l)).collect();
        assert_eq!(l[7], "  ⚠ No summary: no Claude usage left");
        // Nothing said yet.
        let l: Vec<String> = lines(&view(&Summary::default(), None), 80, 40).iter().map(|l| plain(l)).collect();
        assert_eq!(l[5], "  No messages yet.");
    }

    #[test]
    fn shows_the_draft_and_why_it_did_not_wake() {
        let summary = Summary::default();
        let v = View { draft: Some("half a\nthought"), notice: Some("this conversation is open in another terminal"), ..view(&summary, None) };
        let l: Vec<String> = lines(&v, 80, 40).iter().map(|l| plain(l)).collect();
        assert_eq!(&l[5..8], ["  ✎ Unsent draft, back in the prompt on wake", "  │ half a", "  │ thought"]);
        assert_eq!(l[l.len() - 2], "  ⚠ this conversation is open in another terminal");
        assert!(l[l.len() - 1].starts_with("  Any key wakes it up"));
    }

    #[test]
    fn fits_a_small_terminal() {
        let summary = Summary { text: Some(format!("## Last steps\n{}", "- a step that was taken\n".repeat(30))), ..Summary::default() };
        let last = ("a long question ".repeat(40), String::new());
        for (cols, rows) in [(80, 24), (40, 16), (120, 50), (24, 12)] {
            let l = lines(&view(&summary, Some(&last)), cols, rows);
            assert!(l.len() < rows, "{cols}x{rows}: {} lines", l.len());
            let widest = l.iter().map(|l| cells(&plain(l))).max().unwrap_or(0);
            assert!(widest <= cols.max(24), "{cols}x{rows}: {widest} columns");
            assert!(plain(l.last().unwrap()).starts_with("  Any key wakes it up"));
        }
        // Wide terminals keep the text to a readable width.
        let l = lines(&view(&summary, Some(&last)), 240, 50);
        assert!(l.iter().all(|l| cells(&plain(l)) <= MAX_WIDTH + 2 * PAD.len()));
    }
}
