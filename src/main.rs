//! electric-sheep: free the memory of idle Claude Code (and pi) sessions.
//!
//! Invoked through a `claude` or `pi` symlink it is the shim: interactive
//! sessions run under the hibernating wrapper, everything else execs the real
//! program.
//! Invoked as `electric-sheep` it is the management CLI.

mod args;
mod detect;
mod draft;
mod cli;
mod codex;
mod compact;
mod herdr;
mod hook;
mod leader;
mod leftovers;
mod memory;
mod migrate;
mod pi;
mod retry;
mod session;
mod state;
mod summary;

use std::os::unix::process::CommandExt;
use std::path::Path;

const USAGE: &str = "\
electric-sheep: free the memory of idle Claude Code sessions

usage:
  claude [args...]                   via the shim: run Claude, hibernate when idle
  electric-sheep run [args...]     same, without the shim
  pi [args...]                       via the `pi` shim: the same for pi sessions
  electric-sheep pi [args...]      same, without the shim
  codex [args...]                    via the `codex` shim: the same for Codex sessions
  electric-sheep codex [args...]   same, without the shim
  electric-sheep status [--json|--watch]  wrapped sessions, their state and memory
  electric-sheep sleep <pid|id|pane|--current|all>  hibernate now (if nothing holds it awake)
  electric-sheep wake <pid|id|pane|--current|all>   resume a hibernated session
  electric-sheep hold <session...> [--ttl SECS] [--reason TEXT]
                                     keep sessions awake: for SECS, or until `unhold`
  electric-sheep unhold <session...>
  electric-sheep asleep <session id> [--agent codex] [--cwd DIR] [--title TEXT] [--since SECS] [-- flags...]
                                     start on the sleep screen, Claude not running: for a
                                     conversation that was asleep before a reboot
  electric-sheep migrate [--dry-run|--confirm] [--only PANE...] [--exclude PANE...]
                                     move claude agents already running in herdr panes under the wrapper
  electric-sheep install [--write-rc]  put the `claude` (and `pi`) shims on PATH
  electric-sheep uninstall
  electric-sheep config            show the effective config
  electric-sheep config set <key> <value>

a session is named by its PID, a session id prefix, a herdr pane or Herdr terminal, or `all`.
";

fn shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_claude(cfg.real_claude.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("electric-sheep: real `claude` not found (set real_claude in {})", state::config_path().display()))?;
    if !args::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("claude").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Claude, real, args)?.run()
}

/// `asleep <session id> [--cwd DIR] [--title TEXT] [--since SECS] [-- flags...]`.
/// Folder, title and flags default to what the journal recorded when the
/// session last went to sleep; `--since` is when that was (seconds since the
/// epoch), so the sleep screen and lists keep counting from then.
fn asleep(args: Vec<String>) -> anyhow::Result<i32> {
    let Some((id, rest)) = args.split_first().filter(|(id, _)| draft::plain_id(id)) else {
        anyhow::bail!("usage: electric-sheep asleep <session id> [--agent codex] [--cwd DIR] [--title TEXT] [--since SECS] [-- flags...]");
    };
    let (own, flags) = match rest.iter().position(|a| a == "--") {
        Some(i) => (&rest[..i], Some(rest[i + 1..].to_vec())),
        None => (rest, None),
    };
    let past = state::last_sleep(id).unwrap_or_default();
    let option = |name: &str| own.iter().position(|a| a == name).and_then(|i| own.get(i + 1)).cloned();
    let cwd = option("--cwd").or_else(|| past["cwd"].as_str().map(String::from));
    if let Some(dir) = cwd.filter(|d| Path::new(d).is_dir()) {
        std::env::set_current_dir(dir)?;
    }
    let flags = flags.unwrap_or_else(|| {
        past["flags"].as_array().map(|f| f.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    });
    let cfg = state::Config::load();
    // Whose conversation: said, or as the journal has it.
    let whose = option("--agent").or_else(|| past["agent"].as_str().map(String::from));
    let (agent, real, flags) = match whose.as_deref() {
        Some("codex") => (session::Agent::Codex, args::find_real_codex(cfg.real_codex.as_deref(), args::Wait::No), codex::own_server(flags)),
        Some("claude") | None => (session::Agent::Claude, args::find_real_claude(cfg.real_claude.as_deref(), args::Wait::No), flags),
        Some(other) => anyhow::bail!("asleep: no way to start a {other} session asleep (claude and codex only)"),
    };
    let real = real.ok_or_else(|| anyhow::anyhow!("real `{}` not found (see {})", agent.name(), state::config_path().display()))?;
    let title = option("--title").or_else(|| past["title"].as_str().map(String::from));
    let since = option("--since").and_then(|s| s.parse::<f64>().ok());
    session::Session::new(agent, real, flags)?.run_asleep(id.clone(), title, since)
}

fn pi_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_pi(cfg.real_pi.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("electric-sheep: real `pi` not found (set real_pi in {})", state::config_path().display()))?;
    if !pi::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("pi").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Pi, real, args)?.run()
}

fn codex_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_codex(cfg.real_codex.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("electric-sheep: real `codex` not found (set real_codex in {})", state::config_path().display()))?;
    if !codex::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("codex").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Codex, real, codex::own_server(args))?.run()
}

fn main() {
    let mut argv = std::env::args();
    let argv0 = argv.next().unwrap_or_default();
    let rest: Vec<String> = argv.collect();
    let invoked_as = Path::new(&argv0).file_name().and_then(|n| n.to_str()).unwrap_or("");

    let result = if invoked_as == "claude" {
        shim(rest)
    } else if invoked_as == "pi" {
        pi_shim(rest)
    } else if invoked_as == "codex" {
        codex_shim(rest)
    } else {
        let (cmd, tail) = rest.split_first().map(|(c, t)| (c.as_str(), t.to_vec())).unwrap_or(("", vec![]));
        match cmd {
            "run" => shim(tail),
            "pi" => pi_shim(tail),
            "codex" => codex_shim(tail),
            "__pty-leader" if !tail.is_empty() => Ok(leader::run(&tail[0], &tail[1..])),
            "__migrate-later" if tail.len() == 1 => Ok(migrate::run_later(&tail[0])),
            "__detect" => {
                // Debug: classify a screen read from stdin; optional window title arg.
                let mut screen = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut screen).ok();
                let d = detect::claude().detect(&screen, tail.first().map(String::as_str).unwrap_or(""));
                println!("{:?} {}", d.state, d.rule.unwrap_or_default());
                Ok(0)
            }
            "__summarize" if tail.len() >= 2 => Ok(summary::run(&tail[0], Path::new(&tail[1]), tail.get(2).map_or("claude", String::as_str))),
            "__sweep" if tail.len() == 1 => Ok(leftovers::run(Path::new(&tail[0]))),
            "hook" if tail.len() == 1 => hook::run(Path::new(&tail[0])).map(|_| 0),
            "status" => cli::status(&tail).map(|_| 0),
            "migrate" => migrate::run(&tail),
            "sleep" => cli::signal(&tail, false).map(|_| 0),
            "wake" => cli::signal(&tail, true).map(|_| 0),
            "hold" => cli::hold(&tail, true).map(|_| 0),
            "unhold" => cli::hold(&tail, false).map(|_| 0),
            "asleep" => asleep(tail),
            "install" => cli::install(tail.iter().any(|a| a == "--write-rc")).map(|_| 0),
            "uninstall" => cli::uninstall().map(|_| 0),
            "config" if tail.first().is_some_and(|a| a == "set") && tail.len() == 3 => cli::set_config(&tail[1], &tail[2]).map(|_| 0),
            "config" if tail.is_empty() => cli::show_config().map(|_| 0),
            "config" => Err(anyhow::anyhow!("usage: electric-sheep config  |  electric-sheep config set <key> <value>")),
            "-V" | "--version" | "version" => {
                println!("electric-sheep {}", env!("CARGO_PKG_VERSION"));
                Ok(0)
            }
            _ => {
                print!("{USAGE}");
                Ok(if cmd.is_empty() || cmd == "help" || cmd == "-h" || cmd == "--help" { 0 } else { 2 })
            }
        }
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("electric-sheep: {e:#}");
            std::process::exit(1);
        }
    }
}
