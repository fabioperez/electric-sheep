//! Memory: what a session's whole process tree holds, and whether the
//! machine is running short.
//!
//! Claude's own RSS is only part of a session: its MCP servers and tool
//! shells are children. One `ps` gives every process with its parent, so a
//! tree is summed (and its leftovers found, see leftovers.rs) without a
//! fork per process.

use std::process::Command;

use crate::state::Config;

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub rss_kb: u64,
    /// `ps -o lstart`: with the pid, names one process even after the pid
    /// number is used again.
    pub started: String,
    pub args: String,
}

/// Every process, from one `ps`. Empty when `ps` cannot run.
pub fn table() -> Vec<Proc> {
    Command::new("ps")
        // -ww: never cut a command line short, whatever the width.
        .args(["-A", "-ww", "-o", "pid=,ppid=,rss=,lstart=,args="])
        .env("LC_ALL", "C")
        .output()
        .map(|o| parse(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// `pid ppid rss <lstart: five words> args...`, one process per line.
pub fn parse(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (pid, ppid, rss_kb) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.parse().ok()?);
            let started: Vec<&str> = f.by_ref().take(5).collect();
            if started.len() < 5 {
                return None;
            }
            Some(Proc { pid, ppid, rss_kb, started: started.join(" "), args: f.collect::<Vec<_>>().join(" ") })
        })
        .collect()
}

/// Everything below `root`, not `root` itself.
pub fn descendants(procs: &[Proc], root: u32) -> Vec<&Proc> {
    let mut out: Vec<&Proc> = vec![];
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for p in procs.iter().filter(|p| p.ppid == parent && p.pid != root) {
            // A pid seen twice would be a loop in a table read mid-change.
            if !out.iter().any(|o| o.pid == p.pid) {
                out.push(p);
                parents.push(p.pid);
            }
        }
    }
    out
}

/// RSS of `root` and everything below it.
pub fn tree_kb(procs: &[Proc], root: u32) -> u64 {
    let own = procs.iter().find(|p| p.pid == root).map_or(0, |p| p.rss_kb);
    own + descendants(procs, root).iter().map(|p| p.rss_kb).sum::<u64>()
}

/// How short the machine is on memory, as far as it says.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pressure {
    /// macOS `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical.
    pub level: Option<u32>,
    /// Swap left, and how much there is. macOS grows swap as it goes, so no
    /// swap at all (total 0) is not a shortage.
    pub swap_free_mb: Option<f64>,
    pub swap_total_mb: Option<f64>,
}

fn sysctl(name: &str) -> Option<String> {
    let o = Command::new("sysctl").args(["-n", name]).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// `total = 33792.00M  used = 32953.06M  free = 838.94M  (encrypted)`
pub fn parse_swapusage(s: &str) -> (Option<f64>, Option<f64>) {
    let field = |name: &str| {
        let rest = s.split_once(&format!("{name} = "))?.1;
        rest.split_whitespace().next()?.trim_end_matches('M').parse::<f64>().ok()
    };
    (field("total"), field("free"))
}

fn meminfo_mb(s: &str, name: &str) -> Option<f64> {
    let line = s.lines().find(|l| l.starts_with(name))?;
    line.split_whitespace().nth(1)?.parse::<f64>().ok().map(|kb| kb / 1024.0)
}

/// `/proc/meminfo`: `SwapTotal:  8388604 kB`.
pub fn parse_meminfo(s: &str) -> (Option<f64>, Option<f64>) {
    (meminfo_mb(s, "SwapTotal:"), meminfo_mb(s, "SwapFree:"))
}

/// Linux has no pressure level of its own to read without privileges on
/// every kernel, so one is read off `MemAvailable`, the kernel's estimate
/// of what can still be handed out without swapping: under 15% of memory is
/// 2 (warn), under 5% is 4 (critical), on macOS's scale.
pub fn meminfo_level(s: &str) -> Option<u32> {
    let (total, available) = (meminfo_mb(s, "MemTotal:")?, meminfo_mb(s, "MemAvailable:")?);
    (total > 0.0).then(|| match available / total {
        share if share < 0.05 => 4,
        share if share < 0.15 => 2,
        _ => 1,
    })
}

pub fn pressure() -> Pressure {
    if cfg!(target_os = "macos") {
        let (total, free) = sysctl("vm.swapusage").map(|s| parse_swapusage(&s)).unwrap_or_default();
        Pressure {
            level: sysctl("kern.memorystatus_vm_pressure_level").and_then(|s| s.parse().ok()),
            swap_free_mb: free,
            swap_total_mb: total,
        }
    } else {
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let (total, free) = parse_meminfo(&meminfo);
        Pressure { level: meminfo_level(&meminfo), swap_free_mb: free, swap_total_mb: total }
    }
}

/// Why this session should sleep after the short wait instead of the long
/// one: its tree is over the cap ("rss"), or the machine is short
/// ("pressure"). A limit of 0 turns that check off.
pub fn short(cfg: &Config, tree_kb: u64, p: &Pressure) -> Option<&'static str> {
    if cfg.rss_cap_mb > 0 && tree_kb / 1024 >= cfg.rss_cap_mb {
        return Some("rss");
    }
    if cfg.pressure_level > 0 && p.level.is_some_and(|l| l >= cfg.pressure_level) {
        return Some("pressure");
    }
    if cfg.swap_free_mb > 0
        && p.swap_total_mb.is_some_and(|t| t > 0.0)
        && p.swap_free_mb.is_some_and(|f| f < cfg.swap_free_mb as f64)
    {
        return Some("pressure");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "\
    1     0  18432 Thu Nov 19 09:43:06 2026     /sbin/launchd
  500     1   2048 Tue Dec  1 07:00:00 2026     electric-sheep __pty-leader /bin/claude
  501   500 400000 Tue Dec  1 07:00:01 2026     claude --resume abc
  502   501  90000 Tue Dec  1 07:00:05 2026     node /opt/mcp-server/index.js --stdio
  503   501   3000 Tue Dec  1 07:10:00 2026     /bin/zsh -c source /x/shell-snapshots/s.sh && sleep 9
  504   503    700 Tue Dec  1 07:10:00 2026     sleep 9
  600     1 300000 Tue Dec  1 06:00:00 2026     claude
garbage line
";

    #[test]
    fn parses_ps_lines() {
        let procs = parse(PS);
        assert_eq!(procs.len(), 7);
        assert_eq!(procs[3], Proc {
            pid: 502,
            ppid: 501,
            rss_kb: 90000,
            started: "Tue Dec 1 07:00:05 2026".into(),
            args: "node /opt/mcp-server/index.js --stdio".into(),
        });
    }

    #[test]
    fn sums_a_tree_and_nothing_else() {
        let procs = parse(PS);
        let below: Vec<u32> = descendants(&procs, 501).iter().map(|p| p.pid).collect();
        assert_eq!(below.len(), 3);
        assert!(below.contains(&502) && below.contains(&503) && below.contains(&504));
        assert_eq!(tree_kb(&procs, 501), 400000 + 90000 + 3000 + 700);
        assert_eq!(tree_kb(&procs, 500), 2048 + 400000 + 90000 + 3000 + 700);
        assert_eq!(tree_kb(&procs, 600), 300000); // the other session is not counted
        assert_eq!(tree_kb(&procs, 999), 0);
    }

    #[test]
    fn a_process_that_is_its_own_parent_does_not_loop() {
        let procs = parse("  7     7  10 Tue Dec  1 07:00:00 2026     odd\n  8     7  10 Tue Dec  1 07:00:00 2026     kid\n");
        assert_eq!(descendants(&procs, 7).len(), 1);
    }

    #[test]
    fn reads_swap() {
        let (total, free) = parse_swapusage("total = 33792.00M  used = 32953.06M  free = 838.94M  (encrypted)");
        assert_eq!((total, free), (Some(33792.0), Some(838.94)));
        let (total, free) = parse_meminfo("MemTotal: 100 kB\nSwapTotal:       2097152 kB\nSwapFree:        1048576 kB\n");
        assert_eq!((total, free), (Some(2048.0), Some(1024.0)));
    }

    #[test]
    fn reads_a_pressure_level_off_available_memory() {
        let meminfo = |available: u64| format!("MemTotal:       16000000 kB\nMemFree:          100000 kB\nMemAvailable:   {available} kB\n");
        assert_eq!(meminfo_level(&meminfo(8_000_000)), Some(1));
        assert_eq!(meminfo_level(&meminfo(2_000_000)), Some(2));
        assert_eq!(meminfo_level(&meminfo(500_000)), Some(4));
        assert_eq!(meminfo_level("MemTotal: 16000000 kB\n"), None); // a kernel without MemAvailable
        assert_eq!(meminfo_level(""), None);
    }

    #[test]
    fn free_swap_alone_is_not_a_shortage_unless_asked_for() {
        // macOS at rest: 1.1 GB free of 37.9 GB of swap, pressure level 2.
        let p = Pressure { level: Some(2), swap_free_mb: Some(1100.0), swap_total_mb: Some(37_900.0) };
        assert_eq!(short(&Config::default(), 0, &Pressure { swap_free_mb: Some(100.0), ..p }), None);
        let asked = Config { swap_free_mb: 512, ..Config::default() };
        assert_eq!(short(&asked, 0, &Pressure { swap_free_mb: Some(100.0), ..p }), Some("pressure"));
    }

    #[test]
    fn decides_when_memory_is_short() {
        let cfg = Config { rss_cap_mb: 1500, pressure_level: 4, swap_free_mb: 512, ..Config::default() };
        let calm = Pressure { level: Some(2), swap_free_mb: Some(900.0), swap_total_mb: Some(4096.0) };
        assert_eq!(short(&cfg, 400 * 1024, &calm), None);
        assert_eq!(short(&cfg, 1500 * 1024, &calm), Some("rss"));
        assert_eq!(short(&cfg, 0, &Pressure { level: Some(4), ..calm }), Some("pressure"));
        assert_eq!(short(&cfg, 0, &Pressure { swap_free_mb: Some(100.0), ..calm }), Some("pressure"));
        // No swap file yet is not "no swap left".
        assert_eq!(short(&cfg, 0, &Pressure { level: Some(1), swap_free_mb: Some(0.0), swap_total_mb: Some(0.0) }), None);
        // Unknown (ps or sysctl failed) never triggers.
        assert_eq!(short(&cfg, 0, &Pressure::default()), None);
        // 0 turns a check off.
        let off = Config { rss_cap_mb: 0, pressure_level: 0, swap_free_mb: 0, ..Config::default() };
        assert_eq!(short(&off, 9000 * 1024, &Pressure { level: Some(4), swap_free_mb: Some(1.0), swap_total_mb: Some(4096.0) }), None);
    }
}
