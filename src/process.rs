// A command owns a session. Tools such as timeout(1) move their children to
// another process group, so a group signal alone would leave them running.
use crate::*;
use std::collections::BTreeSet;

fn table() -> Vec<(i32, i32, i32)> {
    if cfg!(target_os = "linux") {
        return fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let pid = e.file_name().to_str()?.parse().ok()?;
                let stat = fs::read_to_string(e.path().join("stat")).ok()?;
                // The name in parentheses can itself contain spaces.
                let mut f = stat.rsplit_once(')')?.1.split_whitespace().skip(1);
                Some((pid, f.next()?.parse().ok()?, f.next()?.parse().ok()?))
            })
            .collect();
    }
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid="])
        .output()
    else {
        return vec![];
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace().map(|n| n.parse().ok());
            Some((f.next()??, f.next()??, f.next()??))
        })
        .collect()
}
/// The leader, everything below it and everything still in its group or session.
pub fn family(leader: i32) -> BTreeSet<i32> {
    members(&table(), leader)
}
/// The same, from a table of process, parent and group.
pub fn members(rows: &[(i32, i32, i32)], leader: i32) -> BTreeSet<i32> {
    let mut found: BTreeSet<i32> = rows
        .iter()
        .filter(|(pid, _, group)| {
            *pid == leader || *group == leader || unsafe { libc::getsid(*pid) } == leader
        })
        .map(|r| r.0)
        .collect();
    loop {
        let before = found.len();
        for (pid, parent, _) in rows {
            if found.contains(parent) {
                found.insert(*pid);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}
pub fn signal(pids: &BTreeSet<i32>, signals: &[i32]) {
    for &pid in pids.iter().filter(|p| **p > 1) {
        for &s in signals {
            unsafe {
                libc::kill(pid, s);
            }
        }
    }
}
/// Lists before the first signal: a process in a session of its own is traced
/// through its parents, and they may not outlive it. Lists again after, for
/// what was forked in between.
pub fn signal_all(leader: i32, signals: &[i32]) -> BTreeSet<i32> {
    let mut pids = family(leader);
    unsafe {
        for &s in signals {
            libc::kill(-leader, s);
        }
    }
    pids.extend(family(leader));
    signal(&pids, signals);
    pids
}
/// Run by the watchdog while it still holds the worker's locks. A process can
/// fork between the listing and the signal, so look again until none is left.
pub fn reap(leader: i32) {
    if leader <= 1 {
        return;
    }
    for _ in 0..20 {
        let mut left = signal_all(leader, &[libc::SIGKILL]);
        left.remove(&leader); // Possibly an unreaped zombie of the worker.
        if left.is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}
