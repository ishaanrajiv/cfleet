// A command owns a session. Tools such as timeout(1) move their children to
// another process group, so a group signal alone would leave them running.
use crate::*;
use std::collections::BTreeSet;

/// Every process of a job has this in its environment: the job's key, after
/// those of the jobs it is nested in. It tells whose a process is that left the
/// session and whose parents have ended.
pub const MARK: &str = "CFLEET_JOBS";
fn names(environment: &[u8], key: &str) -> bool {
    environment.split(|b| *b == 0).any(|e| {
        e.strip_prefix(MARK.as_bytes())
            .and_then(|e| e.strip_prefix(b"="))
            .is_some_and(|v| v.split(|b| *b == b':').any(|k| k == key.as_bytes()))
    })
}
#[cfg(target_os = "macos")]
fn environment(pid: i32, buffer: &mut Vec<u8>) -> Option<&[u8]> {
    // The system hides it for its own programs, such as /bin/sleep.
    buffer.resize(1 << 20, 0);
    let mut size = buffer.len();
    let mut what = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let rc = unsafe {
        libc::sysctl(
            what.as_mut_ptr(),
            what.len() as u32,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| &buffer[..size])
}
#[cfg(not(target_os = "macos"))]
fn environment(pid: i32, buffer: &mut Vec<u8>) -> Option<&[u8]> {
    *buffer = fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(buffer)
}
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
    limits::capture("ps", &["-axo", "pid=,ppid=,pgid="])
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace().map(|n| n.parse().ok());
            Some((f.next()??, f.next()??, f.next()??))
        })
        .collect()
}
/// The leader, everything below it and everything still in its group or session.
/// With the job's key, also what has left them.
fn family(leader: i32, key: Option<&str>) -> BTreeSet<i32> {
    let rows = table();
    let mut found = members(&rows, leader);
    if let Some(key) = key {
        let mut buffer = vec![];
        for (pid, ..) in &rows {
            if !found.contains(pid) && environment(*pid, &mut buffer).is_some_and(|e| names(e, key))
            {
                found.insert(*pid);
            }
        }
    }
    found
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
pub fn signal_all(leader: i32, key: Option<&str>, signals: &[i32]) -> BTreeSet<i32> {
    let mut pids = family(leader, key);
    unsafe {
        for &s in signals {
            libc::kill(-leader, s);
        }
    }
    pids.extend(family(leader, key));
    signal(&pids, signals);
    pids
}
/// Run by the watchdog while it still holds the worker's locks. A process can
/// fork between the listing and the signal, so look again until none is left.
pub fn reap(leader: i32, key: Option<&str>) {
    if leader <= 1 {
        return;
    }
    for _ in 0..20 {
        let mut left = signal_all(leader, key, &[libc::SIGKILL]);
        left.remove(&leader); // Possibly an unreaped zombie of the worker.
        if left.is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_job_is_told_by_its_whole_key() {
        let has = |text: &[u8], key| names(text, key);
        assert!(has(b"A=1\0CFLEET_JOBS=7-1:8-1\0B=2", "8-1"));
        assert!(has(b"CFLEET_JOBS=7-1:8-1", "7-1"));
        assert!(!has(b"CFLEET_JOBS=7-1:8-12\0", "8-1"));
        assert!(!has(b"MY_CFLEET_JOBS=8-1\0", "8-1"));
    }
}
