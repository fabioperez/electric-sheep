<div align="center">

# 🐑💤 electric-sheep

### Idle Claude Code sessions: **~300 MB → 2 MB**

Put idle sessions to sleep. Wake them with one keystroke.

[![ci](https://github.com/fabioperez/electric-sheep/actions/workflows/ci.yml/badge.svg)](https://github.com/fabioperez/electric-sheep/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![platform](https://img.shields.io/badge/platform-macOS-lightgrey)

</div>

---

Every open Claude Code session holds **250–500 MB of RAM**, even one you
haven't touched in days. `electric-sheep` stops the idle ones and shows a
sleep screen in their place. Press a key and the same conversation is back in
about 2 seconds.

|             | Awake   | Asleep     |
|-------------|---------|------------|
| 1 session   | ~300 MB | **2 MB**   |
| 10 sessions | ~3 GB   | **20 MB**  |
| 50 sessions | ~15 GB  | **100 MB** |

```
  💤 Fix flaky auth test
  api  ·  fix-auth-test  ·  asleep 2 h  ·  freed 312 MB  ·  36c15390
  ──────────────────────────────────────────────────────────────────────────

  ❯ can you pin the clock in the token test and run the suite 20 times?

  ⏺ Summary (Sonnet)
    About
    Fixing the flaky auth test in the api repo.
    Last steps
    • Pinned the clock in the token test; the suite passed 20 runs in a row
    Open points
    • The same race in the refresh path is not fixed yet

  ──────────────────────────────────────────────────────────────────────────
  Any key wakes it up  ·  what you type lands in the prompt  ·  ^C shell
```

Works with **Claude Code** and **Codex**, on **macOS**.

## Install

Needs [`cargo`](https://rustup.rs).

```sh
cargo install --git https://github.com/fabioperez/electric-sheep
electric-sheep install --write-rc
```

Open a new shell and use `claude` (and `codex`) like you always do.

Sessions that were already running are not affected until you restart them.

## What it does

- **Sleeps idle sessions** after an hour, and only when nothing can be lost.
- **Sleeps them sooner when memory is short**: after 5 minutes if a session
  grew too big or macOS reports memory pressure.
- **Stops what a session left behind**, like an MCP server's browser that
  outlived Claude.
- **Shows where you were**: folder, branch, and a short summary of the
  conversation.
- **Keeps your unsent draft** and puts it back in the prompt on wake.

## When a session sleeps

A session sleeps after `idle_minutes` (60) without use. It stays awake while:

- Claude is working, or a background shell, Monitor or subagent is running
- a dialog or permission prompt is open, or you are mid-keystroke
- a `/loop` or scheduled cron job is pending
- Remote Control is on
- you put a [hold](#commands) on it

Waking resumes the conversation with your original flags, the permission mode
you had switched to (a session left in plan mode wakes in plan mode) and the
directories you added with `/add-dir`.

## Commands

```
$ electric-sheep status
     PID  AGENT  STATE    FOR    MEMORY  HELD BY          TITLE
 3727942  claude asleep  2h14m     2 MB                   Fix flaky auth test
 3729120  claude held      41m   318 MB  cron e3946f1b    Nightly report loop
 3731877  claude awake      3m   296 MB                   Refactor billing
 3733410  codex  asleep    52m     2 MB                   Port the parser to Rust

4 sessions, 2 asleep · using 618 MB · freed 495 MB
```

| Command | What it does |
|---|---|
| `status [--watch\|--json]` | List sessions, their state and memory |
| `sleep <session\|all>` | Sleep now, if nothing holds the session awake |
| `wake <session\|all>` | Resume without switching tabs |
| `hold <session> [--ttl SECS] [--reason TEXT]` | Keep a session awake, for a while or until `unhold` |
| `unhold <session>` | Release a hold |
| `asleep <session id>` | Open a session straight on its sleep screen (after a reboot, say) |
| `config` | Show every setting and its value |
| `config set <key> <value>` | Change one setting |
| `migrate [--dry-run]` | In herdr: move running agents under electric-sheep |
| `install [--write-rc]` / `uninstall` | Add or remove the `claude` and `codex` shims |

A `<session>` is a PID, the start of a session id, a herdr pane, or `--current`.

## Settings

`~/.config/electric-sheep/config.toml`. Changes apply to running sessions.

| Key | Default | What it does |
|---|---|---|
| `idle_minutes` | `60` | Sleep after this long without use |
| `exclude_dirs` | `[]` | Sessions in these folders never sleep |
| `sleep_with_draft` | `true` | `false`: unsent text keeps a session awake |
| `compact_while_asleep` | `true` | Compact big sleeping conversations before the prompt cache expires |
| `pressure_idle_minutes` | `5` | The shorter wait, used when memory is short |
| `rss_cap_mb` | `1500` | A session holding more than this counts as short on memory |
| `pressure_level` | `4` | macOS memory pressure that counts as short: `2` warn, `4` critical |
| `swap_free_mb` | `0` | Less free swap than this counts as short. Off by default |
| `cleanup_leftovers` | `true` | Stop processes a session left running |
| `cleanup_keep` | `["claude-mem", "chroma"]` | Regexes: command lines that are never stopped |
| `summary` | `true` | Summarize the conversation on the sleep screen |
| `summary_model` | `"claude-sonnet-5-5"` | The model that writes it |
| `summary_codex` | `false` | Summarize Codex conversations too |

Setting a memory check to `0` turns it off. With `config set`, write a list as
`a, b`.

> [!NOTE]
> If the config file has an error, nothing sleeps, is cleaned up, summarized
> or compacted until you fix it. `electric-sheep status` tells you what is
> wrong. Falling back to defaults would undo choices like `exclude_dirs`.

## In more detail

<details>
<summary><b>Sleeping sooner when memory is short</b></summary>

<br>

Two things switch a session from `idle_minutes` to `pressure_idle_minutes`:

- **The session is big.** Its whole process tree (Claude, its MCP servers and
  tool shells) holds more than `rss_cap_mb`.
- **The Mac is short on memory.** macOS reports a pressure level
  (`kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical) at or
  above `pressure_level`.

Free swap is ignored unless you set `swap_free_mb`. macOS grows swap as it
goes, so little free swap is normal.

</details>

<details>
<summary><b>Cleaning up leftover processes</b></summary>

<br>

Processes that Claude started and that outlive it are asked to exit, then
killed. This happens after a sleep and after a normal exit.

Only processes that were seen in that Claude's own process tree are touched.
Each is tracked by pid and start time, so a reused pid is never mistaken for
a leftover.

To spare something, add a regex for its command line to `cleanup_keep`.
`cleanup_leftovers = false` turns cleanup off.

</details>

<details>
<summary><b>The sleep screen and its summary</b></summary>

<br>

The header shows the title, then the folder, the git branch, how long the
session has been asleep, how much memory that freed, and the start of the
session id (enough to name it to `wake`, `sleep` or `hold`).

Under it is your last message, and for Claude sessions a summary: what the
conversation was about, the last steps, and what is still open. Until the
summary is ready, you see Claude's last answer instead. Markdown in either is
rendered: bold, `code`, lists and tables.

**What is sent where.** The summary is written by `claude -p` on your own
Claude account. It receives the end of the conversation, tool output included,
up to 60,000 characters.

- `summary = false` turns it off.
- Codex conversations are not summarized by default, because that would send
  an OpenAI conversation to Anthropic. Set `summary_codex = true` to allow it.
- No summary is started while memory is short.

**Keys on the sleep screen**

- Any key wakes the session. What you typed lands in the prompt.
- Text sent by another agent (`hc send`, a sub-agent's note) wakes it too, and
  is delivered as the first prompt.
- Ctrl+C closes the session, gives you the shell, and prints the command to
  open the conversation again.

If the conversation was opened in another terminal while it slept, the session
stays asleep and tells you where it is open.

</details>

<details>
<summary><b>Unsent drafts</b></summary>

<br>

A session with text in the prompt still sleeps. The draft is shown on the
sleep screen and is back in the prompt on wake, unsent, line breaks included.
Whatever you type to wake the session lands after it.

The draft is also saved in `~/.local/state/electric-sheep/drafts/`, so it
survives a reboot.

How it works: the wrapper loads a small Claude Code mod for that process only
(`--plugin-dir`, nothing is installed). The mod reads the prompt and fills it
back in after `--resume`.

A draft keeps the session awake instead when:

- it holds an image or a collapsed paste (`[Pasted text #1 +29 lines]`),
  because the mod can only read the placeholder
- the mod can't load (an older Claude Code, or mods turned off)
- the session is Codex, which has no way to put a draft back

</details>

<details>
<summary><b>Compacting while asleep</b></summary>

<br>

Claude compacts a big idle conversation just before its one-hour prompt cache
expires, so your next message doesn't reprocess all of it. A sleeping session
has no Claude running to do that, so electric-sheep does it: it runs
`claude -p --resume <id> /compact` in the background, one session at a time.

It follows Claude's own rules, read from your machine: whether idle compaction
is on, the token minimum and the timing (200K tokens and about 54 minutes by
default), and the `idleCompaction`, `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS` and
`DISABLE_AUTO_COMPACT` overrides. When Claude wouldn't compact, neither does
electric-sheep.

Waking the session cancels a compaction in progress.

</details>

<details>
<summary><b>Codex</b></summary>

<br>

Where Codex is installed, `electric-sheep install` adds a `codex` shim too.
`electric-sheep codex [args]` does the same without the shim.

The wrapper uses no Codex hooks. It reads the screen and the session log
(`~/.codex/sessions/…/rollout-…-<id>.jsonl`), and wakes the session with
`codex resume <flags> <id>` in the same folder.

Things to know:

- **Codex runs with `--no-daemon`.** By default every Codex window shares one
  background server, so putting a window to sleep would free almost nothing.
  To keep the shared server, start the real `codex` by its path. That session
  is then not wrapped.
- **A background terminal keeps the session awake.** A command Codex left
  running, like a dev server, would end with it.
- **A draft keeps the session awake**, since Codex can't restore one.
- An approval mode changed inside the session is not carried over a sleep.

</details>

<details>
<summary><b>herdr</b></summary>

<br>

In [herdr](https://herdr.dev), install it as a plugin instead (needs `cargo`):

```sh
herdr plugin install fabioperez/electric-sheep
```

Then run **Set up the electric-sheep shim** once. The plugin adds these actions:

- **Hibernate this Claude agent** / **Wake this Claude agent**
- **Hibernate all idle Claude agents**
- **Claude hibernation status**: a live popup of sessions and memory
- **Move running Claude agents under electric-sheep**

The last one restarts each running agent in place, keeping its session, name
and permission mode. It skips agents that are working, waiting on you, or
holding unsent text, background work or a pending timer.
`electric-sheep migrate --dry-run` shows the list first.

Sleeping agents keep their name, get a 💤 label, and wake on
`herdr agent prompt`. In the Herdr app (`hc`), they show up in the Sleeping
list.

</details>

<details>
<summary><b>How it works</b></summary>

<br>

`install` puts a `claude` shim ahead of the real one on your `PATH`. The shim
runs Claude Code on a terminal it owns and passes everything through
untouched. Ctrl+Z, `fg`, resizing and `claude -p` work as usual, in any
terminal, tmux or SSH session.

When the session goes idle, the shim stops Claude and draws the sleep screen.
On your first keystroke it runs `claude --resume <id>` and replays what you
typed.

Every sleep, wake, refused sleep and cleanup is logged to
`~/.local/state/electric-sheep/journal.jsonl`.

</details>

## Limitations

- macOS only. [claude-hibernate](https://github.com/novarii/claude-hibernate),
  which this is a fork of, also runs on Linux.
- Waking takes as long as `claude --resume`, about 2–3 seconds.
- Sessions started with your own `--settings` flag never sleep.
- A sleeping session can't be reached: it drops out of other Claude sessions'
  agent list, and messages pushed to it (artifact comments, channels) don't
  reach it.
- Waking restarts MCP servers, so anything they kept in memory starts fresh.
- Your `SessionEnd` and `SessionStart` hooks run on every sleep and wake.
- A new Claude Code dialog that the detection rules don't know yet could look
  idle until the rules update. Text you typed is still protected.

## Credits

A fork of [novarii/claude-hibernate](https://github.com/novarii/claude-hibernate),
which built the wrapper, the shim and the herdr plugin. Added here: sleeping
on memory pressure, leftover cleanup, the sleep-screen summary, Codex support,
holds and the journal.

Detecting whether Claude is working, idle or waiting on a dialog uses the
agent-detection rules from [herdr](https://github.com/herdrdev/herdr)
(Apache-2.0). electric-sheep bundles them and refreshes them daily. See
[NOTICE](NOTICE).

---

<sub>An independent project, not affiliated with or endorsed by Anthropic. MIT licensed.</sub>
