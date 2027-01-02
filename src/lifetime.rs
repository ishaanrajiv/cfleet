// A one-shot watchdog inherits the worker's capacity and mirror locks.
// The command announces its session before exec. EOF ends that session even if
// the worker itself was killed or the command was suspended. The lookup needs
// more than async-signal-safe calls, so the watchdog starts a helper for it and
// keeps the locks until the helper is done. Nothing is killed before the lookup:
// a process in a session of its own is traced through its parents. Only after an
// ordinary end the group goes first, so that such a process may stay.
use crate::*;
use std::os::{
    fd::AsRawFd,
    unix::{ffi::OsStringExt, net::UnixStream, process::CommandExt},
};

pub struct Guard {
    monitor: libc::pid_t,
    channel: Option<UnixStream>,
}
impl Guard {
    pub fn arm(cmd: &mut Command, key: &str) -> Result<Self> {
        let (read, write) = UnixStream::pair()?;
        let rx = read.as_raw_fd();
        let tx = write.as_raw_fd();
        let helper = std::ffi::CString::new(env::current_exe()?.into_os_string().into_vec())?;
        let verb = c"__reap";
        let key = std::ffi::CString::new(key)?;
        // Worker already has a heartbeat thread. Only async-signal-safe
        // system calls are allowed in the forked branch, including on error.
        unsafe {
            let monitor = libc::fork();
            if monitor < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if monitor == 0 {
                libc::close(tx);
                let mut group: libc::pid_t = 0;
                let mut n = 0;
                let size = std::mem::size_of_val(&group);
                while n < size {
                    let rc = libc::read(rx, (&raw mut group).cast::<u8>().add(n).cast(), size - n);
                    if rc == 0 {
                        libc::_exit(0)
                    }
                    if rc > 0 {
                        n += rc as usize;
                    }
                }
                let mut byte = 0u8;
                let mut finished = false;
                loop {
                    let rc = libc::read(rx, (&raw mut byte).cast(), 1);
                    if rc == 0 {
                        break;
                    }
                    finished |= rc > 0;
                }
                if group > 1 {
                    if finished {
                        libc::kill(-group, libc::SIGKILL);
                    }
                    let mut digits = [0u8; 12];
                    let mut at = digits.len() - 1;
                    let mut n = group;
                    while n > 0 {
                        at -= 1;
                        digits[at] = b'0' + (n % 10) as u8;
                        n /= 10;
                    }
                    let child = libc::fork();
                    if child == 0 {
                        let args = [
                            helper.as_ptr(),
                            verb.as_ptr(),
                            digits.as_ptr().add(at).cast(),
                            if finished {
                                std::ptr::null()
                            } else {
                                key.as_ptr()
                            },
                            std::ptr::null(),
                        ];
                        libc::execv(helper.as_ptr(), args.as_ptr());
                        libc::_exit(127);
                    }
                    let mut status = -1;
                    while child > 0
                        && libc::waitpid(child, &mut status, 0) < 0
                        && errno() == libc::EINTR
                    {}
                    if status != 0 {
                        libc::kill(-group, libc::SIGKILL);
                    }
                }
                libc::_exit(0);
            }
            cmd.pre_exec(move || {
                let pid = libc::getpid();
                let size = std::mem::size_of_val(&pid);
                if libc::write(tx, (&raw const pid).cast(), size) != size as isize {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
            Ok(Self {
                monitor,
                channel: Some(write),
            })
        }
    }
}
impl Guard {
    /// The command ended by itself. What it left behind in a session of its own,
    /// such as a build server for the next job, may stay.
    pub fn finished(mut self) {
        use std::io::Write;
        if let Some(channel) = &mut self.channel {
            let _ = channel.write_all(&[1]);
        }
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.channel.take());
        unsafe {
            while libc::waitpid(self.monitor, std::ptr::null_mut(), 0) < 0 {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }
}
// Keep the leader unreaped until the watchdog has finished. This keeps
// the group ID from ever being recycled under the watchdog.
pub fn exited(pid: u32) -> Result<bool> {
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(e.into());
        }
        // macOS also reports a child that is only stopped, with a zero result.
        // Taking that for its end would kill every job that is paused.
        Ok(info.si_pid() != 0
            && matches!(
                info.si_code,
                libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
            ))
    }
}
/// Takes the end of the command and what it used, with all that it waited for.
/// Every probe is a child of this process too, so the sum over all of them says
/// more than the command did.
pub fn collect(pid: u32) -> Result<(std::process::ExitStatus, libc::rusage)> {
    use std::os::unix::process::ExitStatusExt;
    let mut status = 0;
    unsafe {
        let mut used: libc::rusage = std::mem::zeroed();
        while libc::wait4(pid as libc::pid_t, &mut status, 0, &mut used) < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e.into());
            }
        }
        Ok((std::process::ExitStatus::from_raw(status), used))
    }
}
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}
