//! Plan v2 item 1: a light gate command (`test_scoped` calling `aaf slot`)
//! must not spend its own time budget waiting in the machine-wide heavy
//! queue. The supervisor pauses the command's clock while a real `aaf slot`
//! below it is still waiting for admission.
//!
//! Everything is observed from the host, never read from the command's
//! output (which the repository's scripts control): a waiter is a process in
//! the command's tree whose executable is this same `aaf` binary (by file
//! identity, not `argv[0]`), whose second argument is `slot`, that is not
//! stopped or a zombie, and that has not started its command yet (no child).
//! The pause is capped, so a waiter that never gets a slot still ends.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::RelaySupervisor;
use super::probe::{self, PS};

/// How often the process tree is looked at.
const PROBE_EVERY: Duration = Duration::from_secs(3);
const LSOF: &[&str] = &["/usr/sbin/lsof", "/usr/bin/lsof"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Proc {
    pid: u32,
    ppid: u32,
    pgid: u32,
    stat: String,
    argv1: Option<String>,
    argv0: String,
    argv0_name: String,
    /// Every argument after `argv0`, joined by single spaces.
    args: String,
}

fn parse(listing: &str) -> Vec<Proc> {
    listing
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            let pgid = it.next()?.parse().ok()?;
            let stat = it.next()?.to_string();
            let argv0 = it.next()?;
            let argv0_name = Path::new(argv0)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(argv0)
                .to_string();
            let rest: Vec<&str> = it.collect();
            Some(Proc {
                pid,
                ppid,
                pgid,
                stat,
                // The subcommand: the first argument that is not a global
                // flag (`aaf --json slot ...`).
                argv1: rest
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .map(|a| (*a).to_string()),
                argv0: argv0.to_string(),
                argv0_name,
                args: rest.join(" "),
            })
        })
        .collect()
}

/// Pids of `aaf slot` processes in the tree of process group `root_pgid`
/// that are still waiting: running or sleeping, and without a child.
/// `is_this_aaf` confirms the executable by file identity. Empty unless the
/// waiters and their ancestors are all that runs in the tree: a waiter left
/// in the background beside real work does not stop that work's clock.
///
/// R22: the host load probes a waiting `aaf slot` runs (`sysctl`, `vm_stat`,
/// `iostat`, by absolute path) do not make it look admitted; `is_host_probe`
/// confirms such a child by file identity.
pub(crate) fn waiting_slot_pids(
    listing: &str,
    root_pgid: u32,
    is_this_aaf: &dyn Fn(u32) -> bool,
    is_host_probe: &dyn Fn(u32) -> bool,
) -> Vec<u32> {
    let procs = parse(listing);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in &procs {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    // The group itself and everything below any of its members (helpers
    // that left the group are still below the command).
    let mut tree: HashSet<u32> = procs
        .iter()
        .filter(|p| p.pgid == root_pgid)
        .map(|p| p.pid)
        .collect();
    let mut frontier: Vec<u32> = tree.iter().copied().collect();
    while let Some(pid) = frontier.pop() {
        for &child in children.get(&pid).into_iter().flatten() {
            if tree.insert(child) {
                frontier.push(child);
            }
        }
    }
    let probes: HashSet<u32> = procs
        .iter()
        .filter(|p| tree.contains(&p.pid))
        .filter(|p| probe::is_host_probe_command(&p.argv0, &p.args))
        .filter(|p| children.get(&p.pid).is_none_or(Vec::is_empty))
        .filter(|p| is_host_probe(p.pid))
        .map(|p| p.pid)
        .collect();
    let waiters: Vec<u32> = procs
        .iter()
        .filter(|p| tree.contains(&p.pid))
        .filter(|p| p.argv0_name == "aaf" && p.argv1.as_deref() == Some("slot"))
        .filter(|p| !p.stat.starts_with(['T', 'Z']))
        .filter(|p| {
            children
                .get(&p.pid)
                .is_none_or(|kids| kids.iter().all(|k| probes.contains(k)))
        })
        .filter(|p| is_this_aaf(p.pid))
        .map(|p| p.pid)
        .collect();
    let parent: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut covered: HashSet<u32> = HashSet::new();
    for &w in &waiters {
        let mut pid = w;
        while tree.contains(&pid) && covered.insert(pid) {
            match parent.get(&pid) {
                Some(&up) => pid = up,
                None => break,
            }
        }
    }
    for &w in &waiters {
        covered.extend(children.get(&w).into_iter().flatten().copied());
    }
    let other_work = procs
        .iter()
        .filter(|p| tree.contains(&p.pid) && !p.stat.starts_with('Z'))
        .any(|p| !covered.contains(&p.pid));
    if other_work { Vec::new() } else { waiters }
}

#[cfg(target_os = "linux")]
fn exe_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(target_os = "linux"))]
fn exe_of(pid: u32) -> Option<PathBuf> {
    // The first `txt` entry of a process is its executable.
    let out = probe::tool_output(LSOF, &["-a", "-p", &pid.to_string(), "-d", "txt", "-Fn"])?;
    out.lines()
        .find_map(|l| l.strip_prefix('n'))
        .map(PathBuf::from)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// What the host saw of a command's slot wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SlotWaitReport {
    /// Time the clock was paused for a waiting `aaf slot`.
    pub waited: Duration,
    /// An `aaf slot` below the command was still waiting when the command
    /// was killed for its timeout: it never got its slot.
    pub waiting_at_kill: bool,
    /// The host's last look (at most `PROBE_EVERY` before the end) saw an
    /// `aaf slot` below the command still waiting.
    pub waiting_at_end: bool,
}

/// Light-command supervisor: [`RelaySupervisor`] plus the slot-wait pause.
pub(crate) struct SlotWaitSupervisor {
    relay: RelaySupervisor,
    aaf_exe: Option<PathBuf>,
    cap: Duration,
    last_probe: Option<Duration>,
    last_tick: Option<Duration>,
    waiting: bool,
    /// The last probe's answer, kept past the cap.
    seen_waiting: bool,
    waited: Duration,
    waiting_at_kill: bool,
    /// Tests: stands in for the process-tree probe.
    fake_probe: Option<Box<dyn FnMut(u32) -> bool + Send>>,
}

impl SlotWaitSupervisor {
    #[cfg(test)]
    pub(crate) fn with_probe(cap: Duration, probe: Box<dyn FnMut(u32) -> bool + Send>) -> Self {
        let mut sup = Self::new(cap);
        sup.fake_probe = Some(probe);
        sup
    }

    /// `cap`: the most command time a slot wait may pause.
    pub(crate) fn new(cap: Duration) -> Self {
        Self {
            relay: RelaySupervisor::default(),
            aaf_exe: std::env::current_exe().ok(),
            cap,
            last_probe: None,
            last_tick: None,
            waiting: false,
            seen_waiting: false,
            waited: Duration::ZERO,
            waiting_at_kill: false,
            fake_probe: None,
        }
    }

    /// What was seen of the slot wait.
    pub(crate) fn finish(self) -> SlotWaitReport {
        self.relay.finish();
        SlotWaitReport {
            waited: self.waited,
            waiting_at_kill: self.waiting_at_kill,
            waiting_at_end: self.seen_waiting,
        }
    }

    fn probe(&mut self, pgid: u32) -> bool {
        if let Some(fake) = self.fake_probe.as_mut() {
            return fake(pgid);
        }
        let Some(exe) = self.aaf_exe.as_deref() else {
            return false;
        };
        let Some(listing) =
            probe::tool_output(PS, &["-A", "-ww", "-o", "pid=,ppid=,pgid=,stat=,command="])
        else {
            return false;
        };
        let is_this_aaf = |pid: u32| exe_of(pid).is_some_and(|p| same_file(&p, exe));
        let is_host_probe = |pid: u32| {
            exe_of(pid).is_some_and(|p| {
                probe::HOST_PROBE_TOOLS
                    .iter()
                    .any(|tool| same_file(&p, Path::new(tool)))
            })
        };
        !waiting_slot_pids(&listing, pgid, &is_this_aaf, &is_host_probe).is_empty()
    }
}

impl crate::confine_core::proc::Supervise for SlotWaitSupervisor {
    fn tick(&mut self, pgid: u32, elapsed: Duration) -> bool {
        self.relay.tick(pgid, elapsed);
        if self.waiting
            && let Some(prev) = self.last_tick
        {
            self.waited += elapsed.saturating_sub(prev);
        }
        self.last_tick = Some(elapsed);
        if self
            .last_probe
            .is_none_or(|at| elapsed.saturating_sub(at) >= PROBE_EVERY)
        {
            self.last_probe = Some(elapsed);
            self.seen_waiting = self.probe(pgid);
            self.waiting = self.seen_waiting;
        }
        if self.waited >= self.cap {
            self.waiting = false;
        }
        self.waiting
    }

    fn before_kill(&mut self, pgid: u32) {
        self.relay.before_kill(pgid);
        // One fresh look, past the cap too: still waiting means the command
        // never got its slot (blind review P2-1).
        self.waiting_at_kill = self.probe(pgid);
        self.seen_waiting = self.waiting_at_kill;
    }
}
