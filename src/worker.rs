use crate::*;
use std::{
    io::BufReader,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::Stdio,
    sync::{
        Arc, Mutex,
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
    #[serde(default)]
    pub keep: Vec<String>,
    pub prefix: String,
    pub mirror: String,
    /// The lane's folder under the home folder, where the inventory names one.
    #[serde(default)]
    pub folder: Option<String>,
    pub machine: String,
    pub threads: u32,
    pub argv: Vec<String>,
    pub env: Map<String, String>,
    pub all: bool,
    /// The folder locks of the jobs around this one, where it runs on the same machine.
    #[serde(default)]
    pub held: String,
}
#[derive(Serialize, Deserialize)]
pub struct End {
    #[serde(default)]
    pub peak_mb: u64,
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub paused_ms: u64,
    /// How many simulators `cpu_ms` includes. Absent: nobody looked for any.
    #[serde(default)]
    pub simulators: Option<u32>,
    /// The cores that everything else on the machine kept busy meanwhile.
    #[serde(default)]
    pub others: Option<f64>,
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
            simulators: None,
            others: None,
            reading: None,
            code,
            how: how.into(),
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub struct Pulse {
    pub stop: bool,
    #[serde(skip)]
    pub disconnected: bool,
    pub free: bool,
    pub rank: u32,
    pub remaining_ms: Option<u64>,
}
impl Pulse {
    fn ending(&self) -> End {
        if self.disconnected {
            End::new(255, "disconnected")
        } else {
            End::new(250, "stopped")
        }
    }
}
// Since version 254 it replaces $NAME and ${NAME} in the command by itself,
// before the shell sees it, unless told not to. Older ones don't know the option.
fn expands_variables() -> bool {
    Command::new("systemd-run")
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("--expand-environment"))
}
// systemd keeps a scope that ended at its memory limit, with the reason, until
// it is told to forget it. Any other is gone once its last process is.
fn out_of_memory(unit: &str) -> bool {
    let systemctl = |args: &[&str]| {
        Command::new("systemctl")
            .arg("--user")
            .args(args)
            .arg(unit)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
    };
    let full = systemctl(&["show", "-p", "Result", "--value"])
        .is_ok_and(|o| o.stdout.trim_ascii() == b"oom-kill");
    let _ = systemctl(&["reset-failed"]);
    full
}
// A noninteractive SSH session starts with the system's own folders only.
// Installed tools go first, as in a login shell, unless PATH has them already.
pub fn tool_path() -> Result<std::ffi::OsString> {
    let old = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    let mut first = vec![];
    if cfg!(target_os = "macos") {
        first.push(PathBuf::from("/opt/homebrew/bin"));
        first.push(PathBuf::from("/usr/local/bin"));
    }
    if let Some(home) = env::var_os("HOME") {
        first.push(PathBuf::from(home).join(".local/bin"))
    }
    first.retain(|p| !old.contains(p));
    first.extend(old);
    Ok(env::join_paths(first)?)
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
    base: &Path,
    permit: Option<&capacity::Permit>,
    // The lock of the folder that it holds, if it does
    held: Option<&str>,
    mut poll: impl FnMut() -> Result<Pulse>,
) -> Result<End> {
    use limits::Decision;
    let mut monitor = limits::Monitor::new(&req.policy, base)?;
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
    if cfg!(target_os = "macos")
        && !req.policy.normal
        && req.policy.present(&monitor.reading)
        && let Some(qos) = &req.policy.limits.qos
    {
        let mut clamp = Command::new("/usr/sbin/taskpolicy");
        clamp
            .arg("-c")
            .arg(qos)
            .arg(cmd.get_program())
            .args(cmd.get_args());
        cmd = clamp;
    }
    let memory = req.policy.memory();
    let mut unit = None;
    if req.policy.limits.systemd_scope && !req.policy.nested {
        // A scope keeps the caller's I/O and process group while limiting
        // aggregate CPU use across children that reset their affinity.
        let mut scope = Command::new("systemd-run");
        scope
            .args(["--user", "--scope", "--quiet", "-p"])
            .arg(format!("CPUQuota={}%", u64::from(req.threads) * 100));
        if expands_variables() {
            scope.arg("--expand-environment=no");
        }
        if let Some(gb) = memory {
            let name = format!("cfleet-{}-{}.scope", std::process::id(), now());
            scope
                .arg("-p")
                .arg(format!("MemoryMax={}M", (gb * 1024.0) as u64))
                .arg("-p")
                .arg(format!("MemorySwapMax={}M", (gb * 256.0) as u64))
                .arg(format!("--unit={name}"));
            unit = Some(name);
        } else {
            scope.arg("--collect");
        }
        scope.arg("--").arg(cmd.get_program()).args(cmd.get_args());
        cmd = scope;
    }
    cmd.current_dir(dir);
    // A session of its own also lets a command read the caller's terminal,
    // which a background process group may not.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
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
        cmd.env("PATH", tool_path()?);
    }
    cmd.env("CFLEET_MACHINE", &req.machine)
        .env("CFLEET_THREADS", req.threads.to_string())
        .env("FLEET_MACHINE", &req.machine)
        .env("FLEET_THREADS", req.threads.to_string())
        .env("CFLEET_ACTIVE", "1")
        .env_remove("CFLEET_ON")
        .env_remove("CFLEET_WHY");
    let (parent, mirrors, above) = if req.policy.nested {
        (
            env::var("CFLEET_PARENT")?,
            env::var("CFLEET_MIRRORS").unwrap_or_default(),
            env::var(process::MARK).unwrap_or_default(),
        )
    } else {
        (req.key.clone(), String::new(), String::new())
    };
    cmd.env("CFLEET_PARENT", parent)
        .env(process::MARK, format!("{above}:{}", req.key))
        .env("CFLEET_MIRRORS", format!("{mirrors}:{}", req.mirror));
    cmd.env(
        "CFLEET_HELD",
        match held {
            Some(lock) => format!("{}:{lock}", req.held),
            None => req.held.clone(),
        },
    );
    if !req.policy.normal && (req.policy.present(&monitor.reading) || here) {
        // Only lower the priority of this child.
        unsafe {
            cmd.pre_exec(|| {
                libc::nice(10);
                Ok(())
            });
        }
    }
    let _cpus = permit.map(|p| p.cpus.as_slice()).unwrap_or_default();
    #[cfg(target_os = "linux")]
    if !_cpus.is_empty() {
        unsafe {
            let mut mask: libc::cpu_set_t = std::mem::zeroed();
            for &cpu in _cpus {
                libc::CPU_SET(cpu, &mut mask)
            }
            cmd.pre_exec(move || {
                if libc::sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) != 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let initial = poll()?;
    if initial.stop || cancelled() {
        return Ok(initial.ending());
    }
    let guard = lifetime::Guard::arm(&mut cmd, &req.key)?;
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cfleet: {e}");
            return Ok(End::new(127, "spawn failed"));
        }
    };
    let mut awake =
        if cfg!(target_os = "macos") && req.policy.limits.keep_awake && !req.policy.quick {
            Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        } else {
            None
        };
    let began = Instant::now();
    let ticks = vitals::cpu_ticks();
    let limit = req.policy.limit.map(Duration::from_secs);
    let leader = child.id() as i32;
    let key = Some(req.key.as_str());
    let mark = permit.and_then(|_| vitals::Mark::new(base, &req.key, leader));
    let mut suspended = Instant::now();
    let mut sample = Instant::now();
    let mut paused = None::<Instant>;
    let mut paused_ms = 0;
    let count = cfg!(target_os = "macos") && !req.policy.quick;
    let simulators = Arc::new(Mutex::new(vitals::Simulators::default()));
    let watch = {
        let simulators = simulators.clone();
        let mut looked = None::<Instant>;
        limits::Watch::start(monitor, move || {
            if count && looked.is_none_or(|t| t.elapsed().as_secs() >= 4) {
                simulators.lock().unwrap().look(leader);
                looked = Some(Instant::now());
            }
        })
    };
    let (mut end, used) = loop {
        if lifetime::exited(child.id())? {
            guard.finished();
            let (status, used) = lifetime::collect(child.id())?;
            let end = End::new(
                status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
                if status.success() { "passed" } else { "failed" },
            );
            break (end, used);
        }
        if req.policy.limits.cores.is_some()
            && cfg!(target_os = "linux")
            && sample.elapsed().as_secs() >= 5
        {
            limits::sample_busy(base);
            sample = Instant::now();
        }
        let check = poll();
        if let Ok(p) = &check {
            watch.refresh(p.free, p.rank)
        }
        let timeout = limit.is_some_and(|n| began.elapsed() >= n);
        let state = watch.decision();
        if cancelled()
            || timeout
            || !matches!(&check,Ok(p) if !p.stop)
            || matches!(state, Decision::Stop)
        {
            // Keep the group leader unreaped through both signals to prevent PID reuse.
            // List first: once the leader is gone, a child in a session of its
            // own can no longer be traced back to it.
            let mut ours = process::signal_all(leader, key, &[libc::SIGCONT, libc::SIGTERM]);
            ours.remove(&leader);
            let grace = Instant::now();
            // Each of them gets the time to save, also after the shell has gone.
            while grace.elapsed() < Duration::from_secs(3) {
                // The number of one that is gone may soon be somebody else's.
                ours.retain(|p| unsafe { libc::kill(*p, 0) } == 0);
                if ours.is_empty() && lifetime::exited(child.id())? {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            ours.retain(|p| unsafe { libc::kill(*p, 0) } == 0);
            process::signal(&ours, &[libc::SIGKILL]);
            drop(guard);
            let (_, used) = lifetime::collect(child.id())?;
            let pulse = check?;
            let end = if timeout {
                End::new(124, "timeout")
            } else if cancelled() {
                End::new(cancel_code(), "cancelled")
            } else {
                pulse.ending()
            };
            break (end, used);
        }
        if let Decision::Wait(reason) = state {
            if paused.is_none() {
                eprintln!("cfleet: paused for {reason}");
                if let Some(m) = &mark {
                    m.paused(Some(reason))
                }
                process::signal_all(leader, key, &[libc::SIGSTOP]);
                paused = Some(Instant::now());
                suspended = Instant::now();
            } else if suspended.elapsed().as_secs() >= 1 {
                // Catch what was forked between the listing and the signal.
                process::signal_all(leader, key, &[libc::SIGSTOP]);
                suspended = Instant::now();
            }
        } else if let Some(t) = paused.take() {
            paused_ms += t.elapsed().as_millis() as u64;
            if let Some(m) = &mark {
                m.paused(None)
            }
            process::signal_all(leader, key, &[libc::SIGCONT]);
        }
        thread::sleep(Duration::from_millis(80));
    };
    let ran = began.elapsed();
    if let Some(c) = &mut awake {
        let _ = c.kill();
        let _ = c.wait();
    }
    if let (Some(unit), Some(gb)) = (&unit, memory)
        && out_of_memory(unit)
        && matches!(end.how.as_str(), "passed" | "failed")
    {
        eprintln!(
            "cfleet: OUT OF MEMORY: the job reached its limit of {gb} GB on {}, and the system ended it. The same call will fail again. Use fewer workers or smaller pieces, or --memory {} if it needs that (exit 249)",
            req.machine,
            (gb * 15.0).ceil() / 10.0
        );
        end = End::new(249, "out of memory");
    }
    end.paused_ms = paused_ms + paused.map_or(0, |t| t.elapsed().as_millis() as u64);
    end.reading = Some(watch.reading());
    drop(watch);
    // In KB on Linux and in bytes on macOS.
    let units = if cfg!(target_os = "macos") {
        1048576
    } else {
        1024
    };
    end.peak_mb = (used.ru_maxrss as u64).div_ceil(units);
    end.cpu_ms = ((used.ru_utime.tv_sec + used.ru_stime.tv_sec) * 1000
        + i64::from((used.ru_utime.tv_usec + used.ru_stime.tv_usec) as i32) / 1000)
        as u64;
    if !req.policy.quick {
        let mut simulators = simulators.lock().unwrap();
        if count {
            simulators.look(leader)
        }
        let (n, cpu_ms) = simulators.total();
        end.simulators = Some(n);
        end.cpu_ms += cpu_ms;
        end.others = ticks.zip(vitals::cpu_ticks()).and_then(|(a, b)| {
            let cores = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as f64;
            let share =
                b.0.checked_sub(a.0)? as f64 / b.1.checked_sub(a.1).filter(|t| *t > 0)? as f64;
            let own = end.cpu_ms as f64 / ran.as_millis().max(1) as f64;
            Some((cores * share - own).max(0.))
        });
    }
    Ok(end)
}
type Versions = Map<PathBuf, (u64, u64, i64, i64)>;
// A command may write the same bytes again, and the change time tells. It is
// enough by itself: nothing here reads what a lane has collected in out/.
fn output_versions(out: &Path) -> Result<Versions> {
    use std::os::unix::fs::MetadataExt;
    // The command may have removed it.
    if !out.is_dir() {
        return Ok(Map::new());
    }
    let mut files = Map::new();
    for item in walkdir::WalkDir::new(out) {
        let e = item?;
        if e.file_type().is_file() {
            let m = e.metadata()?;
            files.insert(
                e.path().strip_prefix(out)?.to_owned(),
                (m.ino(), m.size(), m.ctime(), m.ctime_nsec()),
            );
        }
    }
    Ok(files)
}
/// Sets aside what the command wrote to `out`, all of it or nothing.
fn collect(out: &Path, before: &Versions, to: &Path) -> Result<()> {
    let part = to.with_extension("part");
    let done = copy_new(out, before, &part).and_then(|()| {
        if part.exists() {
            fs::rename(&part, to)?
        }
        Ok(())
    });
    if done.is_err() {
        let _ = fs::remove_dir_all(part);
    }
    done
}
fn copy_new(out: &Path, before: &Versions, to: &Path) -> Result<()> {
    for (rel, version) in output_versions(out)? {
        if before.get(&rel) == Some(&version) {
            continue;
        }
        let dest = to.join(&rel);
        mkdir(dest.parent().unwrap())?;
        fs::copy(out.join(rel), dest)?;
    }
    Ok(())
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
    let account = shared_base.as_deref().unwrap_or(base);
    let permit = if req.policy.nested {
        None
    } else {
        let Some(permit) = capacity::Permit::acquire(shared_base.as_deref().unwrap_or(base), req)?
        else {
            let _ = fs::remove_dir_all(base.join("incoming").join(&req.key));
            return finish(End::new(250, "held"));
        };
        Some(permit)
    };
    let dir = match &req.folder {
        Some(folder) => {
            files::safe_folder(folder)?;
            PathBuf::from(env::var_os("HOME").context("no HOME")?).join(folder)
        }
        None => base.join("mirrors").join(&req.mirror),
    };
    ensure!(!dir.is_symlink(), "refusing linked {}", dir.display());
    let mirrors = dir.parent().context("no folder for mirrors")?.to_owned();
    mkdir(&mirrors)?;
    let incoming = base.join("incoming").join(&req.key);
    let lock_dir = base.join("locks");
    mkdir(&lock_dir)?;
    let lock_name = if let Some(path) = &req.direct
        && !req.here
    {
        match path.canonicalize() {
            Ok(path) => files::folder_lock(base, &path)?,
            Err(e) => {
                eprintln!("cfleet: {e}");
                return finish(End::new(127, "spawn failed"));
            }
        }
    } else {
        // Two lanes can come to one name: a-b of project x, and b of x-a.
        files::folder_lock(base, &dir)?
    };
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(lock_dir.join(&lock_name))?;
    let held = (!req.policy.quick).then_some(lock_name.as_str());
    if !req.policy.quick {
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    let p = poll()?;
                    if p.stop || cancelled() {
                        return finish(p.ending());
                    }
                    thread::sleep(Duration::from_millis(80))
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if let Some(path) = &req.direct {
        let end = execute(req, path, req.here, account, permit.as_ref(), held, poll)?;
        return finish(end);
    }
    if !req.policy.quick {
        mkdir(&dir)?;
        files::sweep(base);
        let caps = &req.policy.limits;
        if let Err(e) = files::prune(
            base,
            &req.mirror,
            req.folder.is_some().then_some(dir.as_path()),
            caps.max_cache_gb.saturating_mul(1 << 30),
            caps.min_disk_gb,
        ) {
            eprintln!("cfleet: cache maintenance: {e}")
        }
        if let Some(seed) = &req.seed {
            files::seed(&mirrors, &dir, &req.prefix, seed)?
        }
        let copied = files::apply(&incoming, &dir, req.seed.as_deref(), &req.keep);
        if copied.is_err() || files::retain(base, &incoming, &req.mirror).is_err() {
            let _ = fs::remove_dir_all(&incoming);
        }
        if let Err(e) = copied {
            eprintln!("cfleet: staging failed: {e}");
            return finish(End::new(253, "not sent"));
        }
    }
    if req.policy.quick {
        if req.folder.is_some() {
            mkdir(&dir)?;
        }
        let end = execute(req, &dir, false, account, permit.as_ref(), held, poll)?;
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
    let mut end = execute(req, &dir, false, account, permit.as_ref(), held, poll)?;
    // What is there may be from an earlier job, if this one never began.
    let ran = !matches!(
        end.how.as_str(),
        "held" | "graphics unavailable" | "spawn failed"
    );
    if ran
        && !matches!(end.how.as_str(), "stopped" | "cancelled" | "disconnected")
        && let Err(e) = collect(&out, &before, &result.join("out"))
    {
        eprintln!(
            "cfleet: {} could not collect the results: {e:#}. They stay in the lane's out/ there. Another run in the lane with --fetch all brings them",
            req.machine
        );
        end.how = "not fetched".into();
        if end.code == 0 {
            end.code = 252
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
                    if !latest.stop {
                        latest.disconnected = true;
                    }
                    latest.stop = true;
                    break;
                }
            }
        }
        let elapsed = last.elapsed();
        Ok(Pulse {
            disconnected: latest.disconnected || elapsed > Duration::from_secs(20),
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
#[derive(Debug)]
pub struct NoBuild(String, PathBuf);
impl std::fmt::Display for NoBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this cfleet came without a build for {} (a matching one can also go to {})",
            self.0,
            self.1.display()
        )
    }
}
impl std::error::Error for NoBuild {}
/// From the output of `uname -sm`.
pub fn platform(uname: &str) -> Option<(&'static str, &'static str)> {
    Some(match uname.trim() {
        "Linux x86_64" => ("linux", "x86_64"),
        "Linux aarch64" => ("linux", "aarch64"),
        "Darwin arm64" => ("macos", "aarch64"),
        _ => return None,
    })
}
// A release archive has every platform's build in workers/, and installing it
// keeps them by the digest of the build they came with. Those always match,
// so they go before one that somebody put into the state directory.
fn build_for(home: &Path, os: &str, arch: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?.canonicalize()?;
    if os == env::consts::OS && arch == env::consts::ARCH {
        return Ok(exe);
    }
    let name = format!("{os}-{arch}");
    let dir = exe.parent().context("no program folder")?;
    let own = home.join("workers").join(&name).join("cfleet");
    [
        Some(dir.join("workers").join(&name).join("cfleet")),
        install::workers(&exe).map(|p| p.join(&name).join("cfleet")),
        Some(own.clone()),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
    .ok_or_else(|| NoBuild(name, own).into())
}
pub fn prepare(home: &Path, host: &str, mirror: &str, expected_os: &str) -> Result<String> {
    let answer = files::ssh_open(host).arg("uname -sm").output()?;
    if answer.status.code() == Some(255) {
        return Err(Offline.into());
    }
    ensure!(answer.status.success(), "cannot probe {host}");
    let out = String::from_utf8(answer.stdout)?;
    let (os, arch) =
        platform(&out).with_context(|| format!("unsupported worker platform {}", out.trim()))?;
    ensure!(
        os == expected_os,
        "{host} reports {os}, expected {expected_os}"
    );
    let local = build_for(home, os, arch)?;
    let sum = files::digest(&local)?;
    let bin = format!(".cache/cfleet/bin/{sum}");
    let check = format!(
        "umask 077 && mkdir -p .cache/cfleet/bin .cache/cfleet/incoming .cache/cfleet/mirrors/{mirror} .cache/cfleet/inputs/{mirror} && if test -x {bin}; then echo ready; else echo upload; fi"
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
    tail: Option<&tail::Tail>,
    mut beat: impl FnMut() -> Result<Pulse>,
) -> Result<i32> {
    let first = beat()?;
    let mut command = if let Some((host, bin)) = target {
        let mut c = files::ssh_alone(host);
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
    let tee = tail
        .map(|t| tail::Tee::attach(t, &mut command, target.is_some()))
        .transpose()?;
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    // It holds the pipes' other ends, which only the job may keep open.
    drop(command);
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
    if let Some(tee) = tee {
        tee.finish()
    }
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
