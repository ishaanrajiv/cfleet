// A separate supervisor watches the lifetime of the submitting process. The
// actual rsync and its SSH subprocesses share a group, never a live mirror.
use crate::*;
use std::{ffi::OsString, os::unix::process::CommandExt, process::Stdio, time::Instant};
pub fn run(cmd: &Command) -> Result<u64> {
    use std::io::{Read, Seek};
    let mut stats = tempfile::tempfile_in(home()?)?;
    let mut supervisor = Command::new(env::current_exe()?)
        .args(["__transfer", "--"])
        .args(cmd.get_args())
        .stdout(stats.try_clone()?)
        .stdin(Stdio::piped())
        .spawn()?;
    let mut pipe = supervisor.stdin.take();
    loop {
        if let Some(status) = supervisor.try_wait()? {
            ensure!(status.success(), "transfer ended ({status})");
            stats.rewind()?;
            let mut raw = String::new();
            stats.take(64 * 1024).read_to_string(&mut raw)?;
            let bytes = raw
                .lines()
                // The second is what the rsync that comes with macOS calls it.
                .find_map(|s| {
                    s.strip_prefix("Literal data:")
                        .or_else(|| s.strip_prefix("Unmatched data:"))
                })
                .and_then(|s| s.split_whitespace().next()?.replace(',', "").parse().ok());
            return Ok(bytes.unwrap_or_default());
        }
        if worker::cancelled() {
            drop(pipe.take());
        }
        thread::sleep(Duration::from_millis(35));
    }
}
pub fn supervise(args: Vec<OsString>) -> Result<i32> {
    worker::signals();
    let mut child = Command::new("rsync")
        .env("LC_ALL", "C")
        .env("PATH", worker::tool_path()?)
        .args(args)
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(s.code().unwrap_or(1));
        }
        let mut p = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut p, 1, 40) };
        if rc > 0 || worker::cancelled() || start.elapsed() > Duration::from_secs(3600) {
            let pg = -(child.id() as i32);
            unsafe {
                libc::kill(pg, libc::SIGTERM);
            }
            thread::sleep(Duration::from_millis(120));
            unsafe {
                libc::kill(pg, libc::SIGKILL);
            }
            child.wait()?;
            return Ok(143);
        }
    }
}
