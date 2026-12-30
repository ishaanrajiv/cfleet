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
pub fn cancelled() -> bool {
    SIGNAL.load(Ordering::Relaxed) != 0
}
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub key: String,
    pub mirror: String,
    pub machine: String,
    pub threads: u32,
    pub argv: Vec<String>,
    pub env: Map<String, String>,
    pub all: bool,
}
#[derive(Serialize, Deserialize)]
pub struct End {
    pub code: i32,
    pub how: String,
}
impl End {
    pub fn new(code: i32, how: &str) -> Self {
        Self {
            code,
            how: how.into(),
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub struct Pulse {
    pub stop: bool,
    pub remaining_ms: Option<u64>,
}
pub fn execute(
    req: &Request,
    dir: &Path,
    here: bool,
    mut poll: impl FnMut() -> Result<bool>,
) -> Result<End> {
    let mut cmd = Command::new(req.argv.first().context("missing command")?);
    cmd.args(&req.argv[1..]).current_dir(dir).process_group(0);
    if !here {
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
    cmd.env("CFLEET_MACHINE", &req.machine)
        .env("CFLEET_THREADS", req.threads.to_string());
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
    if poll()? || cancelled() {
        return Ok(End::new(250, "stopped"));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cfleet: {e}");
            return Ok(End::new(127, "spawn failed"));
        }
    };
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(End::new(
                status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
                if status.success() { "passed" } else { "failed" },
            ));
        }
        let check = poll();
        if cancelled() || !matches!(check, Ok(false)) {
            let group = -(child.id() as i32);
            // The child is a process group leader and is deliberately not reaped
            // until both signals have been sent, preventing PID reuse.
            unsafe {
                libc::kill(group, libc::SIGTERM);
            }
            thread::sleep(Duration::from_millis(150));
            unsafe {
                libc::kill(group, libc::SIGKILL);
            }
            child.wait()?;
            check?;
            return Ok(if cancelled() {
                End::new(130, "cancelled")
            } else {
                End::new(250, "stopped")
            });
        }
        thread::sleep(Duration::from_millis(80));
    }
}
pub fn mirrored(base: &Path, req: &Request, poll: impl FnMut() -> Result<bool>) -> Result<End> {
    valid(&req.mirror)?;
    valid(&req.key)?;
    let dir = base.join("mirrors").join(&req.mirror);
    let out = dir.join("out");
    let before = if req.all {
        Map::new()
    } else {
        files::tree(&out)?
    };
    let end = execute(req, &dir, false, poll)?;
    let result = base.join("results").join(&req.key);
    mkdir(&result)?;
    if end.how != "stopped" && end.how != "cancelled" {
        for (rel, digest) in files::tree(&out)? {
            if before.get(&rel) == Some(&digest) || out.join(&rel).is_symlink() {
                continue;
            }
            let dest = result.join("out").join(&rel);
            mkdir(dest.parent().unwrap())?;
            fs::copy(out.join(rel), dest)?;
        }
    }
    save(&result.join("end.json"), &end)?;
    Ok(end)
}
pub fn serve() -> Result<i32> {
    signals();
    let base = PathBuf::from(env::var_os("HOME").context("no HOME")?).join(".cache/cfleet");
    let mut input = BufReader::new(std::io::stdin()).lines();
    let req: Request = serde_json::from_str(&input.next().context("no job")??)?;
    let first: Pulse = serde_json::from_str(&input.next().context("no initial heartbeat")??)?;
    let (tx, rx) = mpsc::channel();
    tx.send(first)?;
    thread::spawn(move || {
        for line in input {
            let Some(p) = line
                .ok()
                .and_then(|v| serde_json::from_str::<Pulse>(&v).ok())
            else {
                break;
            };
            if tx.send(p).is_err() {
                break;
            }
        }
    });
    let mut last = Instant::now();
    let mut deadline = None;
    mirrored(&base, &req, || {
        loop {
            match rx.try_recv() {
                Ok(p) => {
                    last = Instant::now();
                    if p.stop {
                        return Ok(true);
                    }
                    deadline = p.remaining_ms.map(|n| last + Duration::from_millis(n));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(true),
            }
        }
        Ok(last.elapsed() > Duration::from_secs(20)
            || deadline.is_some_and(|d| Instant::now() >= d))
    })?;
    Ok(0)
}

// Only the SSH transport exists in V1. The same binary serves one job and
// exits. A foreign target requires a matching build in the coordinator cache.
pub fn prepare(home: &Path, host: &str, mirror: &str, expected_os: &str) -> Result<String> {
    let platform = files::ssh(host).arg("uname -sm").output()?;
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
        "umask 077 && mkdir -p .cache/cfleet/bin .cache/cfleet/mirrors/{mirror} && if test -x {bin}; then echo ready; else echo upload; fi"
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
    host: &str,
    bin: &str,
    req: &Request,
    mut beat: impl FnMut() -> Result<Pulse>,
) -> Result<()> {
    let first = beat()?;
    let mut child = files::ssh(host)
        .arg(format!("exec {bin} __worker"))
        .stdin(Stdio::piped())
        .spawn()?;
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
            thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    })();
    drop(stdin);
    let status = child.wait()?;
    if !status.success() {
        sending?;
        bail!("worker connection ended ({status})")
    }
    Ok(())
}
