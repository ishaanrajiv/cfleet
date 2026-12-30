use crate::*;
use std::{
    io::BufReader,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::Stdio,
    sync::{
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
    time::Instant,
};
static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn caught(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed)
}
pub fn signals() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // The handler only stores the signal number, leaving cleanup to the polling loop.
        unsafe {
            libc::signal(sig, caught as *const () as libc::sighandler_t);
        }
    }
}
pub fn cancel_code() -> i32 {
    match SIGNAL.load(Ordering::Relaxed) {
        0 => 130,
        signal => 128 + signal,
    }
}
pub fn cancelled() -> bool {
    SIGNAL.load(Ordering::Relaxed) != 0
}
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub policy: limits::Policy,
    pub demand: capacity::Demand,
    pub key: String,
    pub direct: Option<PathBuf>,
    pub here: bool,
    pub seed: Option<String>,
    pub prefix: String,
    pub mirror: String,
    pub machine: String,
    pub threads: u32,
    pub argv: Vec<String>,
    pub env: Map<String, String>,
    pub all: bool,
}
#[derive(Serialize, Deserialize)]
pub struct End {
    #[serde(default)]
    pub peak_mb: u64,
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub paused_ms: u64,
    #[serde(default)]
    pub reading: Option<limits::Reading>,
    pub code: i32,
    pub how: String,
}
impl End {
    pub fn new(code: i32, how: &str) -> Self {
        Self {
            peak_mb: 0,
            cpu_ms: 0,
            paused_ms: 0,
            reading: None,
            code,
            how: how.into(),
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub struct Pulse {
    pub stop: bool,
    pub free: bool,
    pub rank: u32,
    pub remaining_ms: Option<u64>,
}
// Shell selection belongs to the executing host. Direct calls already
// supply an argv and must never be re-parsed as shell code.
fn shell(os: &str) -> &'static str {
    match os {
        "macos" => "/bin/zsh",
        _ => "/bin/bash",
    }
}
pub fn execute(
    req: &Request,
    dir: &Path,
    here: bool,
    mut poll: impl FnMut() -> Result<Pulse>,
) -> Result<End> {
    use limits::Decision;
    let mut monitor = limits::Monitor::new(&req.policy);
    match monitor.update(false) {
        Decision::Wait(reason) => {
            eprintln!("cfleet: waiting for {reason}");
            return Ok(End::new(250, "held"));
        }
        Decision::Stop => return Ok(End::new(251, "graphics unavailable")),
        Decision::Run => (),
    }
    let first = req.argv.first().context("missing command")?;
    let mut cmd = if req.direct.is_some() {
        let mut cmd = Command::new(first);
        cmd.args(&req.argv[1..]);
        cmd
    } else {
        ensure!(req.argv.len() == 1, "expected a single shell command");
        let mut cmd = Command::new(shell(env::consts::OS));
        cmd.args(["-c", first]);
        cmd
    };
    if req.policy.limits.systemd_scope && !req.policy.nested {
        // A scope keeps the caller's I/O and process group while limiting
        // aggregate CPU use across children that reset their affinity.
        let mut scope = Command::new("systemd-run");
        scope
            .args(["--user", "--scope", "--quiet", "--collect", "-p"])
            .arg(format!("CPUQuota={}%", u64::from(req.threads) * 100))
            .arg("--")
            .arg(cmd.get_program())
            .args(cmd.get_args());
        cmd = scope;
    }
    cmd.current_dir(dir).process_group(0);
    if here {
        // The supervisor uses stdin for heartbeats. FD 3 carries the caller's stdin.
        use std::os::fd::FromRawFd;
        let input = unsafe { libc::fcntl(3, libc::F_DUPFD_CLOEXEC, 4) };
        ensure!(input >= 0, "missing caller input");
        cmd.stdin(unsafe { fs::File::from_raw_fd(input) });
    } else {
        cmd.stdin(Stdio::null());
    }
    for (k, v) in &req.env {
        let value = if let Some(s) = v.strip_prefix("~/") {
            format!("{}/{}", env::var("HOME")?, s)
        } else {
            v.clone()
        };
        cmd.env(k, value);
    }
    if !here && !req.env.contains_key("PATH") {
        let mut paths =
            env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
        if let Some(home) = env::var_os("HOME") {
            paths.push(PathBuf::from(home).join(".local/bin"))
        }
        if cfg!(target_os = "macos") {
            paths.push(PathBuf::from("/opt/homebrew/bin"))
        }
        cmd.env("PATH", env::join_paths(paths)?);
    }
    cmd.env("CFLEET_MACHINE", &req.machine)
        .env("CFLEET_THREADS", req.threads.to_string())
        .env("FLEET_MACHINE", &req.machine)
        .env("FLEET_THREADS", req.threads.to_string())
        .env("CFLEET_ACTIVE", "1")
        .env_remove("CFLEET_ON")
        .env_remove("CFLEET_WHY");
    let (parent, mirrors) = if req.policy.nested {
        (
            env::var("CFLEET_PARENT")?,
            env::var("CFLEET_MIRRORS").unwrap_or_default(),
        )
    } else {
        (req.key.clone(), String::new())
    };
    cmd.env("CFLEET_PARENT", parent)
        .env("CFLEET_MIRRORS", format!("{mirrors}:{}", req.mirror));
    if !req.policy.normal && (req.policy.present(&monitor.reading) || here) {
        // Only lower the priority of this child.
        unsafe {
            cmd.pre_exec(|| {
                libc::nice(10);
                Ok(())
            });
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Preserve the inherited CPU mask, narrowing it to the granted width.
        // Spread competing jobs over different starting cores.
        unsafe {
            let mut mask: libc::cpu_set_t = std::mem::zeroed();
            let size = std::mem::size_of_val(&mask);
            if libc::sched_getaffinity(0, size, &mut mask) == 0 {
                let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
                    .filter(|&i| libc::CPU_ISSET(i, &mask))
                    .collect();
                if cpus.len() > req.threads as usize {
                    libc::CPU_ZERO(&mut mask);
                    for &cpu in cpus
                        .iter()
                        .cycle()
                        .skip(std::process::id() as usize % cpus.len())
                        .take(req.threads as usize)
                    {
                        libc::CPU_SET(cpu, &mut mask)
                    }
                    cmd.pre_exec(move || {
                        if libc::sched_setaffinity(0, size, &mask) != 0 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    });
                }
            }
        }
    }
    if poll()?.stop || cancelled() {
        return Ok(End::new(250, "stopped"));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cfleet: {e}");
            return Ok(End::new(127, "spawn failed"));
        }
    };
    let began = Instant::now();
    let limit = req.policy.limit.map(Duration::from_secs);
    let group = -(child.id() as i32);
    let mut paused = None::<Instant>;
    let mut paused_ms = 0;
    let mut end = loop {
        if let Some(status) = child.try_wait()? {
            break End::new(
                status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
                if status.success() { "passed" } else { "failed" },
            );
        }
        let check = poll();
        if let Ok(p) = &check {
            monitor.refresh(p.free, p.rank)
        }
        let timeout = limit.is_some_and(|n| began.elapsed() >= n);
        let state = monitor.update(true);
        if cancelled()
            || timeout
            || !matches!(&check,Ok(p) if !p.stop)
            || matches!(state, Decision::Stop)
        {
            // Keep the group leader unreaped through both signals to prevent PID reuse.
            unsafe {
                libc::kill(group, libc::SIGCONT);
                libc::kill(group, libc::SIGTERM);
            }
            thread::sleep(Duration::from_millis(150));
            unsafe {
                libc::kill(group, libc::SIGKILL);
            }
            child.wait()?;
            check?;
            break if timeout {
                End::new(124, "timeout")
            } else if cancelled() {
                End::new(cancel_code(), "cancelled")
            } else {
                End::new(250, "stopped")
            };
        }
        if let Decision::Wait(reason) = state {
            if paused.is_none() {
                eprintln!("cfleet: paused for {reason}");
                unsafe {
                    libc::kill(group, libc::SIGSTOP);
                }
                paused = Some(Instant::now())
            }
        } else if let Some(t) = paused.take() {
            paused_ms += t.elapsed().as_millis() as u64;
            unsafe {
                libc::kill(group, libc::SIGCONT);
            }
        }
        thread::sleep(Duration::from_millis(80));
    };
    end.paused_ms = paused_ms + paused.map_or(0, |t| t.elapsed().as_millis() as u64);
    end.reading = Some(monitor.reading);
    // Each one-shot supervisor runs exactly one job. POSIX reports KB on
    // Linux and bytes on macOS.
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut u) == 0 {
            let units = if cfg!(target_os = "macos") {
                1048576
            } else {
                1024
            };
            end.peak_mb = (u.ru_maxrss as u64).div_ceil(units);
            end.cpu_ms = ((u.ru_utime.tv_sec + u.ru_stime.tv_sec) * 1000
                + i64::from((u.ru_utime.tv_usec + u.ru_stime.tv_usec) as i32) / 1000)
                as u64;
        }
    }
    Ok(end)
}
// A command may regenerate the same bytes. Record the change time as well.
fn output_versions(out: &Path) -> Result<Map<PathBuf, String>> {
    use std::os::unix::fs::MetadataExt;
    let mut files = files::tree(out)?;
    for (rel, value) in &mut files {
        let stat = fs::symlink_metadata(out.join(rel))?;
        value.push_str(&format!(
            ":{}:{}:{}",
            stat.ino(),
            stat.ctime(),
            stat.ctime_nsec()
        ));
    }
    Ok(files)
}
fn mirrored(base: &Path, req: &Request, mut poll: impl FnMut() -> Result<Pulse>) -> Result<End> {
    valid(&req.mirror)?;
    valid(&req.key)?;
    let result = base.join("results").join(&req.key);
    mkdir(&result)?;
    let finish = |end: End| -> Result<End> {
        save(&result.join("end.json"), &end)?;
        Ok(end)
    };
    let shared_base = if req.policy.worker_account && req.here {
        Some(PathBuf::from(env::var_os("HOME").context("missing home")?).join(".cache/cfleet"))
    } else {
        None
    };
    let _permit = if req.policy.nested {
        None
    } else {
        let Some(permit) = capacity::Permit::acquire(shared_base.as_deref().unwrap_or(base), req)?
        else {
            let _ = fs::remove_dir_all(base.join("incoming").join(&req.key));
            return finish(End::new(250, "held"));
        };
        Some(permit)
    };
    let mirrors = base.join("mirrors");
    mkdir(&mirrors)?;
    let dir = mirrors.join(&req.mirror);
    let incoming = base.join("incoming").join(&req.key);
    let lock_dir = base.join("locks");
    mkdir(&lock_dir)?;
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(lock_dir.join(&req.mirror))?;
    if !req.policy.quick {
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    if poll()?.stop || cancelled() {
                        return finish(End::new(250, "stopped"));
                    }
                    thread::sleep(Duration::from_millis(80))
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if let Some(path) = &req.direct {
        let end = execute(req, path, req.here, poll)?;
        return finish(end);
    }
    if !req.policy.quick {
        mkdir(&dir)?;
        let caps = &req.policy.limits;
        if let Err(e) = files::prune(
            base,
            &req.mirror,
            caps.max_cache_gb.saturating_mul(1 << 30),
            caps.min_disk_gb,
        ) {
            eprintln!("cfleet: cache maintenance: {e}")
        }
        if let Some(seed) = &req.seed {
            files::seed(&mirrors, &dir, &req.prefix, seed)?
        }
        let copied = files::apply(&incoming, &dir, req.seed.as_deref());
        let _ = fs::remove_dir_all(&incoming);
        if let Err(e) = copied {
            eprintln!("cfleet: staging failed: {e}");
            return finish(End::new(253, "not sent"));
        }
    }
    if req.policy.quick {
        let end = execute(req, &dir, false, poll)?;
        return finish(end);
    }
    let out = dir.join("out");
    ensure!(!out.is_symlink(), "refusing linked out/");
    mkdir(&out)?;
    let before = if req.all {
        Map::new()
    } else {
        output_versions(&out)?
    };
    let end = execute(req, &dir, false, poll)?;

    if end.how != "stopped" && end.how != "cancelled" {
        for (rel, digest) in output_versions(&out)? {
            if before.get(&rel) == Some(&digest) || out.join(&rel).is_symlink() {
                continue;
            }
            let dest = result.join("out").join(&rel);
            mkdir(dest.parent().unwrap())?;
            fs::copy(out.join(rel), dest)?;
        }
    }
    finish(end)
}
pub fn serve(local: bool) -> Result<i32> {
    signals();
    let base = if local {
        home()?
    } else {
        PathBuf::from(env::var_os("HOME").context("no HOME")?).join(".cache/cfleet")
    };
    let mut input = BufReader::new(std::io::stdin()).lines();
    let req: Request = serde_json::from_str(&input.next().context("no job")??)?;
    ensure!(
        local || (!req.policy.nested && !req.here),
        "invalid remote request"
    );
    let first: Pulse = serde_json::from_str(&input.next().context("no initial heartbeat")??)?;
    let (tx, rx) = mpsc::channel();
    tx.send((Instant::now(), first))?;
    thread::spawn(move || {
        for line in input {
            let Some(p) = line
                .ok()
                .and_then(|v| serde_json::from_str::<Pulse>(&v).ok())
            else {
                break;
            };
            if tx.send((Instant::now(), p)).is_err() {
                break;
            }
        }
    });
    let mut last = Instant::now();
    let mut latest = Pulse::default();
    let end = mirrored(&base, &req, || {
        loop {
            match rx.try_recv() {
                Ok((received, p)) => {
                    last = received;
                    latest = p;
                    if latest.stop {
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    latest.stop = true;
                    break;
                }
            }
        }
        let elapsed = last.elapsed();
        Ok(Pulse {
            stop: latest.stop
                || elapsed > Duration::from_secs(20)
                || latest
                    .remaining_ms
                    .is_some_and(|d| elapsed >= Duration::from_millis(d)),
            rank: latest.rank,
            free: latest.free,
            remaining_ms: None,
        })
    })?;
    // 255 on the wire means an SSH error. The JSON receipt always reports
    // the original exit status, including a command that returned 255.
    Ok(if end.code == 255 { 254 } else { end.code })
}

// Only the SSH transport exists in V1. The same binary serves one job and
// exits. A foreign target requires a matching build in the coordinator cache.
#[derive(Debug)]
pub struct Offline;
impl std::fmt::Display for Offline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("worker offline")
    }
}
impl std::error::Error for Offline {}
pub fn prepare(home: &Path, host: &str, mirror: &str, expected_os: &str) -> Result<String> {
    let platform = files::ssh(host).arg("uname -sm").output()?;
    if platform.status.code() == Some(255) {
        return Err(Offline.into());
    }
    ensure!(platform.status.success(), "cannot probe {host}");
    let out = String::from_utf8(platform.stdout)?;
    let (os, arch) = match out.trim() {
        "Linux x86_64" => ("linux", "x86_64"),
        "Linux aarch64" => ("linux", "aarch64"),
        "Darwin arm64" => ("macos", "aarch64"),
        "Darwin x86_64" => ("macos", "x86_64"),
        other => bail!("unsupported worker platform {other}"),
    };
    ensure!(
        os == expected_os,
        "{host} reports {os}, expected {expected_os}"
    );
    let local = if os == env::consts::OS && arch == env::consts::ARCH {
        env::current_exe()?
    } else {
        home.join("workers")
            .join(format!("{os}-{arch}"))
            .join("cfleet")
    };
    let sum = files::digest(&local)
        .with_context(|| format!("need a worker build at {}", local.display()))?;
    let bin = format!(".cache/cfleet/bin/{sum}");
    let check = format!(
        "umask 077 && mkdir -p .cache/cfleet/bin .cache/cfleet/incoming .cache/cfleet/mirrors/{mirror} && if test -x {bin}; then echo ready; else echo upload; fi"
    );
    let r = files::ssh(host).arg(check).output()?;
    ensure!(r.status.success(), "prepare {host}");
    if r.stdout != b"ready\n" {
        let script = format!(
            "set -e; umask 077; t={bin}.$$.tmp; trap 'rm -f \"$t\"' EXIT; cat > \"$t\"; test \"$( (sha256sum \"$t\" 2>/dev/null || shasum -a 256 \"$t\") | cut -d ' ' -f 1)\" = {sum}; chmod 700 \"$t\"; mv \"$t\" {bin}"
        );
        ensure!(
            files::ssh(host)
                .arg(script)
                .stdin(fs::File::open(local)?)
                .status()?
                .success(),
            "worker upload failed"
        );
    }
    Ok(bin)
}
pub fn remote(
    target: Option<(&str, &str)>,
    req: &Request,
    mut beat: impl FnMut() -> Result<Pulse>,
) -> Result<i32> {
    let first = beat()?;
    let mut command = if let Some((host, bin)) = target {
        let mut c = files::ssh(host);
        c.arg(format!("exec {bin} __worker"));
        c
    } else {
        let mut c = Command::new(env::current_exe()?);
        c.args(["__worker", "--local"]);
        c
    };
    if req.here {
        ensure!(target.is_none(), "here must run locally");
        // Keep the original stdin on a separate descriptor across exec.
        let input = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 4) };
        ensure!(input >= 0, "could not preserve stdin");
        use std::os::fd::FromRawFd;
        let fd = unsafe { fs::File::from_raw_fd(input) };
        unsafe {
            command.pre_exec(move || {
                use std::os::fd::AsRawFd;
                if libc::dup2(fd.as_raw_fd(), 3) < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let sending = (|| -> Result<()> {
        writeln!(
            stdin,
            "{}\n{}",
            serde_json::to_string(req)?,
            serde_json::to_string(&first)?
        )?;
        loop {
            if child.try_wait()?.is_some() {
                break;
            }
            let mut pulse = beat()?;
            pulse.stop |= cancelled();
            writeln!(stdin, "{}", serde_json::to_string(&pulse)?)?;
            if pulse.stop {
                break;
            }
            thread::sleep(Duration::from_millis(if target.is_some() {
                160
            } else {
                45
            }));
        }
        Ok(())
    })();
    drop(stdin);
    let status = child.wait()?;
    if let Err(e) = sending
        && !e
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
    {
        return Err(e);
    }
    Ok(status.code().unwrap_or(255))
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_worker_shells() {
        assert_eq!(super::shell("macos"), "/bin/zsh");
        assert_eq!(super::shell("linux"), "/bin/bash");
    }
}
