//! Harness process groups: whether one is gone, and stopping it with proof.
//!
//! Only the system's own answer that no process of the group exists (ESRCH) counts as gone. A group
//! the Node may not signal (EPERM) or a leader whose start time is not the one recorded (its pid was
//! reused) is uncertain: nothing is freed on it and nothing of it is killed.

use std::time::{Duration, Instant};

/// How long the remnants of a finished or killed group may take to disappear.
pub(crate) const GONE_WAIT: Duration = Duration::from_secs(3);

/// What became of a process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopped {
    Gone,
    /// Still runs after TERM and KILL.
    Alive,
    /// Cannot be told (not ours to signal, or the leader is another process now).
    Uncertain,
}

impl Stopped {
    pub fn gone(self) -> bool {
        self == Stopped::Gone
    }
}

enum Probe {
    Gone,
    Alive,
    Uncertain,
}

fn probe(pgid: i64) -> Probe {
    if pgid <= 1 {
        return Probe::Uncertain;
    }
    let r = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if r == 0 {
        return Probe::Alive;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Probe::Gone,
        _ => Probe::Uncertain,
    }
}

/// The start time of process `pid` (seconds since the epoch, with sub-second precision folded in),
/// `None` when it does not exist or cannot be read.
pub(crate) fn start_time(pid: i64) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            )
        };
        if n != size {
            return None;
        }
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
    #[cfg(not(target_os = "macos"))]
    {
        // field 22 of /proc/<pid>/stat, after the command in parentheses
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &s[s.rfind(')')? + 2..];
        let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
        let boot: u64 = std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("btime "))?
            .parse()
            .ok()?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        boot.checked_mul(hz as u64)?.checked_add(ticks)
    }
}

/// The recorded group is still the one the Node started: its leader, if alive, began when recorded.
/// (While any member of a group lives, its id is not given to another group; a dead leader with
/// living members is still ours.)
fn ours(pgid: i64, started: Option<u64>) -> bool {
    match (start_time(pgid), started) {
        (Some(now), Some(then)) => now == then,
        // A missing or unreadable leader is not proof of group ownership. Without a
        // durable group handle (e.g. a cgroup) leave it uncertain for reconciliation.
        (None, _) => false,
        (Some(_), None) => false,
    }
}

/// Is the group gone (without touching it)?
pub(crate) fn state(pgid: i64, started: Option<u64>) -> Stopped {
    match probe(pgid) {
        Probe::Gone => Stopped::Gone,
        Probe::Uncertain => Stopped::Uncertain,
        Probe::Alive if !ours(pgid, started) => Stopped::Uncertain,
        Probe::Alive => Stopped::Alive,
    }
}

/// Observes a group after its leader was reaped, without signalling it. A dying member can
/// briefly make the group unsignalable on macOS; only ESRCH, never elapsed time or an unreadable
/// leader, proves that its durable process record may be removed.
pub(crate) fn wait_gone(pgid: i64, started: Option<u64>) -> Stopped {
    let until = Instant::now() + GONE_WAIT;
    wait_gone_checked(
        || state(pgid, started),
        || {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
            true
        },
    )
}

fn wait_gone_checked(
    mut observe: impl FnMut() -> Stopped,
    mut wait: impl FnMut() -> bool,
) -> Stopped {
    loop {
        let state = observe();
        if state.gone() || !wait() {
            return state;
        }
    }
}

/// The processes the group's leader started (its descendants plus the other members of its group,
/// the leader excluded, pid > 1), only while the recorded leader is provably still the one we
/// started, checked before and after reading the table. Anything uncertain, or `ps` failing, is
/// empty: the Hub then asks.
pub(crate) fn started_by(pgid: i64, started: Option<u64>) -> Vec<u32> {
    if pgid <= 1 || pgid > u32::MAX as i64 || state(pgid, started) != Stopped::Alive {
        return Vec::new();
    }
    let out = match std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,comm="])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return Vec::new(),
    };
    let v = started_in_with_comm(&parse_ps_with_comm(&out), pgid as u32);
    if state(pgid, started) != Stopped::Alive {
        return Vec::new();
    }
    v
}

/// `(pid, ppid, pgid, comm_basename)` rows of `ps -A -o pid=,ppid=,pgid=,comm=` (bad lines skipped).
fn parse_ps_with_comm(out: &str) -> Vec<(u32, u32, u32, String)> {
    out.lines()
        .filter_map(|l| {
            let trimmed = l.trim();
            let mut rest = trimmed;
            let mut nums = [0u32; 3];
            for slot in &mut nums {
                let end = rest.find(char::is_whitespace)?;
                *slot = rest[..end].parse::<u32>().ok()?;
                rest = rest[end..].trim_start();
            }
            let comm = std::path::Path::new(rest)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(rest)
                .to_string();
            Some((nums[0], nums[1], nums[2], comm))
        })
        .collect()
}

#[cfg(test)]
fn parse_ps(out: &str) -> Vec<(u32, u32, u32)> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(|x| x.parse::<u32>().ok());
            Some((it.next()??, it.next()??, it.next()??))
        })
        .collect()
}

#[cfg(test)]
fn started_in(table: &[(u32, u32, u32)], root: u32) -> Vec<u32> {
    let rows: Vec<(u32, u32, u32, String)> = table
        .iter()
        .map(|&(p, pp, pg)| (p, pp, pg, String::new()))
        .collect();
    started_in_with_comm(&rows, root)
}

/// Which processes started under `root` (its descendants plus group members), excluding `root`
/// itself as well as any leading `bwrap` confinement launcher(s) and the single direct wrapped
/// harness adapter they exec.
fn started_in_with_comm(table: &[(u32, u32, u32, String)], root: u32) -> Vec<u32> {
    use std::collections::{HashMap, HashSet};
    if root <= 1 {
        return Vec::new();
    }
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut comms: HashMap<u32, &str> = HashMap::new();
    for (pid, ppid, _, comm) in table {
        kids.entry(*ppid).or_default().push(*pid);
        comms.insert(*pid, comm.as_str());
    }
    let mut excluded: HashSet<u32> = HashSet::from([root]);
    let mut queue = vec![root];
    let mut visited_wrappers = HashSet::new();
    while let Some(node) = queue.pop() {
        if !visited_wrappers.insert(node) {
            continue;
        }
        if comms.get(&node).is_some_and(|c| *c == "bwrap") {
            excluded.insert(node);
            if let Some(children) = kids.get(&node)
                && let [only] = children.as_slice()
            {
                excluded.insert(*only);
                if comms.get(only).is_some_and(|c| *c == "bwrap") {
                    queue.push(*only);
                }
            }
        }
    }
    let mut seen: HashSet<u32> = HashSet::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        for &c in kids.get(&p).into_iter().flatten() {
            if !excluded.contains(&c) || seen.contains(&c) {
                if c != root && seen.insert(c) {
                    stack.push(c);
                }
            } else if seen.insert(c) {
                stack.push(c);
            }
        }
    }
    for (pid, _, pgid, _) in table {
        if *pgid == root && !excluded.contains(pid) {
            seen.insert(*pid);
        }
    }
    let mut v: Vec<u32> = seen
        .into_iter()
        .filter(|p| *p > 1 && !excluded.contains(p))
        .collect();
    v.sort_unstable();
    v
}

/// What a stop sees of a group while it stops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Gone,
    /// Alive, and its leader is the one recorded.
    Ours,
    /// Alive, its leader gone: once the Node signalled the group, its members still dying.
    Leaderless,
    /// Not signalable for now (EPERM; on macOS a dying member can cause it for a moment).
    Unsignalable,
    /// Its leader is another process than the one recorded (or none was recorded).
    Other,
}

fn seen(pgid: i64, started: Option<u64>) -> Seen {
    match probe(pgid) {
        Probe::Gone => Seen::Gone,
        Probe::Uncertain => Seen::Unsignalable,
        Probe::Alive => match (start_time(pgid), started) {
            (Some(now), Some(then)) if now == then => Seen::Ours,
            (None, Some(_)) => Seen::Leaderless,
            _ => Seen::Other,
        },
    }
}

/// Stops the group (TERM, then KILL) and says what became of it.
pub(crate) async fn stop(pgid: i64, started: Option<u64>) -> Stopped {
    stop_checked(
        || seen(pgid, started),
        |signal| unsafe { libc::kill(-(pgid as libc::pid_t), signal) == 0 },
    )
    .await
}

/// Only a group whose recorded leader is proven is signalled first. Once it was, its leader dying
/// before the rest is what a stop looks like: while any member lives the group's id is not given
/// to another group, so a leaderless group is still the one signalled and is waited out (and
/// KILLed). A leader that is another process stops everything.
async fn stop_checked(
    mut seen: impl FnMut() -> Seen,
    mut signal: impl FnMut(i32) -> bool,
) -> Stopped {
    match seen() {
        Seen::Ours => {}
        Seen::Gone => return Stopped::Gone,
        _ => return Stopped::Uncertain,
    }
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        match seen() {
            Seen::Gone => return Stopped::Gone,
            Seen::Other => return Stopped::Uncertain,
            Seen::Ours | Seen::Leaderless => {
                if !signal(sig) {
                    return if seen() == Seen::Gone {
                        Stopped::Gone
                    } else {
                        Stopped::Uncertain
                    };
                }
            }
            // waited out below, never signalled
            Seen::Unsignalable => {}
        }
        for _ in 0..30 {
            match seen() {
                Seen::Gone => return Stopped::Gone,
                Seen::Other => return Stopped::Uncertain,
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    match seen() {
        Seen::Gone => Stopped::Gone,
        Seen::Ours | Seen::Leaderless => Stopped::Alive,
        Seen::Unsignalable | Seen::Other => Stopped::Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_runtime::testkit::{eventually_blocking, eventually_sync};

    #[test]
    fn a_reaped_groups_transient_uncertainty_waits_for_proof() {
        // The leader is reaped before its last dying member disappears. No signal is involved.
        let mut observations = [Stopped::Uncertain, Stopped::Alive, Stopped::Gone].into_iter();
        let mut waits = 0;
        assert_eq!(
            wait_gone_checked(
                || observations.next().expect("stops once absence is proved"),
                || {
                    waits += 1;
                    true
                },
            ),
            Stopped::Gone
        );
        assert_eq!(waits, 2);
    }

    #[test]
    fn a_settling_deadline_never_counts_as_proof_a_group_is_gone() {
        for state in [Stopped::Uncertain, Stopped::Alive] {
            let mut waits = 0;
            let result = wait_gone_checked(
                || state,
                || {
                    waits += 1;
                    waits < 3
                },
            );
            assert_eq!(result, state);
            assert!(!result.gone(), "the durable process record must stay");
            assert_eq!(waits, 3);
        }
        assert_eq!(
            wait_gone_checked(|| Stopped::Gone, || panic!("no wait for an absent group")),
            Stopped::Gone
        );
    }

    #[test]
    fn started_in_is_descendants_and_the_group() {
        let t = parse_ps(
            "  1 0 1\n 100 1 100\n 101 100 100\n 102 101 100\n 103 1 100\n 200 1 200\n 201 200 200\n 104 102 104\n bad line\n",
        );
        // 101, 102 by parent; 103 re-parented but still in the group; 104 its own group but a child
        assert_eq!(started_in(&t, 100), vec![101, 102, 103, 104]);
        assert!(!started_in(&t, 100).contains(&201));
        assert!(started_in(&t, 1).is_empty());
    }

    #[test]
    fn started_by_needs_the_recorded_leader() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 5 & wait"]);
        let mut leader = steve_runtime::testkit::ProcessGuard::spawn_direct(&mut cmd).unwrap();
        let pgid = leader.id() as i64;
        let started = start_time(pgid);
        let mut kids = vec![];
        eventually_blocking(
            "The recorded leader has spawned descendants in its process group.",
            || {
                kids = started_by(pgid, started);
                !kids.is_empty()
            },
        );
        // a wrong start time is a reused pid: nothing is the harness's
        let reused = started_by(pgid, started.map(|s| s + 1));
        leader.kill().unwrap();
        let _ = leader.wait();
        assert!(!kids.is_empty(), "the sleep is the leader's");
        assert!(
            !kids.contains(&(pgid as u32)),
            "the leader itself is excluded"
        );
        assert!(reused.is_empty());
        // a dead group yields nothing
        eventually_blocking(
            "The killed and reaped process group is proved gone.",
            || state(pgid, started) == Stopped::Gone,
        );
        assert!(started_by(pgid, started).is_empty());
    }

    #[tokio::test]
    async fn lost_identity_prevents_escalation() {
        let mut probes = 0;
        let mut signals = vec![];
        let stopped = stop_checked(
            || {
                probes += 1;
                if probes <= 2 { Seen::Ours } else { Seen::Other }
            },
            |s| {
                signals.push(s);
                true
            },
        )
        .await;
        assert_eq!(stopped, Stopped::Uncertain);
        assert_eq!(signals, vec![libc::SIGTERM]);
        assert!(!ours(std::process::id() as i64, None));
    }

    #[tokio::test]
    async fn a_leaderless_group_is_waited_out_and_killed() {
        // the leader dies on TERM, a member it left ignores TERM
        let mut probes = 0;
        let signals = std::cell::RefCell::new(vec![]);
        let stopped = stop_checked(
            || {
                probes += 1;
                match probes {
                    1 | 2 => Seen::Ours,
                    3..=6 => Seen::Leaderless,
                    7 => Seen::Unsignalable,
                    _ if signals.borrow().len() < 2 => Seen::Leaderless,
                    _ => Seen::Gone,
                }
            },
            |s| {
                signals.borrow_mut().push(s);
                true
            },
        )
        .await;
        assert_eq!(stopped, Stopped::Gone);
        assert_eq!(signals.into_inner(), vec![libc::SIGTERM, libc::SIGKILL]);
        // an unproven leader is never signalled first
        let mut signals = vec![];
        let stopped = stop_checked(
            || Seen::Leaderless,
            |s| {
                signals.push(s);
                true
            },
        )
        .await;
        assert_eq!(stopped, Stopped::Uncertain);
        assert!(signals.is_empty());
    }

    /// The leader exits on TERM before the rest of its group does.
    #[tokio::test]
    async fn a_group_whose_leader_dies_first_is_stopped() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "(trap '' TERM; exec sleep 30) & wait"]);
        let mut child = steve_runtime::testkit::ProcessGuard::spawn_direct(&mut cmd).unwrap();
        let pid = child.id() as i64;
        let _guard = steve_runtime::testkit::GroupGuard::new(pid as i32);
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let started = start_time(pid);
        // the member is there before the stop
        eventually_sync(
            "The recorded leader has a group member before shutdown.",
            || !started_by(pid, started).is_empty(),
        )
        .await;
        assert_eq!(stop(pid, started).await, Stopped::Gone);
    }

    #[tokio::test]
    async fn a_group_is_stopped_with_proof() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let mut child = steve_runtime::testkit::ProcessGuard::spawn_direct(&mut cmd).unwrap();
        let pid = child.id() as i64;
        let _guard = steve_runtime::testkit::GroupGuard::new(pid as i32);
        // reaped as it exits (a zombie still counts as a process of the group)
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let started = start_time(pid);
        assert!(started.is_some());
        assert_eq!(state(pid, started), Stopped::Alive);
        // a recorded start time that is not this process's: not ours to kill
        assert_eq!(state(pid, started.map(|s| s + 1)), Stopped::Uncertain);
        assert_eq!(stop(pid, started).await, Stopped::Gone);
        assert_eq!(state(pid, started), Stopped::Gone);
    }

    #[test]
    fn started_in_with_comm_skips_bwrap_wrapper_and_wrapped_adapter() {
        let rows = parse_ps_with_comm(
            "  100   1 100 /usr/bin/bwrap\n  101 100 100 bwrap\n  102 101 100 node\n  103 102 100 sleep\n  104 103 100 cat\n",
        );
        assert_eq!(started_in_with_comm(&rows, 100), vec![103, 104]);
    }
}
