// Draining an occupied host must never depend on a blocking SSH operation.
// Check the destination in a separate thread and hold a real worker permit
// while the current command stops. Closing the pipe releases that permit.
use crate::*;
use std::{
    io::BufReader,
    process::{Child, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
};
#[derive(Serialize, Deserialize)]
struct Claim {
    key: String,
    demand: capacity::Demand,
    policy: limits::Policy,
}
impl Claim {
    fn acquire(&self, base: &Path) -> Result<capacity::Permit> {
        let mut monitor = limits::Monitor::new(&self.policy, base)?;
        ensure!(
            matches!(monitor.update(false), limits::Decision::Run),
            "worker is not ready"
        );
        capacity::Permit::reserve(base, &self.key, &self.demand, &self.policy)?
            .context("no spare slot")
    }
}
pub fn serve() -> Result<i32> {
    let base = PathBuf::from(env::var_os("HOME").context("missing home")?).join(".cache/cfleet");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let claim: Claim = serde_json::from_str(&line)?;
    let _guard = claim.acquire(&base)?;
    println!("ready");
    std::io::stdout().flush()?;
    let mut input = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // Bound stranded holds even if the network disappears without EOF.
    unsafe {
        libc::poll(&mut input, 1, 60000);
    }
    Ok(0)
}
struct Guard {
    remote: Option<Child>,
    _local: Option<capacity::Permit>,
}
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(mut c) = self.remote.take() {
            drop(c.stdin.take());
            thread::spawn(move || {
                let _ = c.wait();
            });
        }
    }
}
impl Guard {
    fn get(claim: Claim, home: &Path, host: Option<String>, os: &str) -> Result<Self> {
        let Some(host) = host else {
            return Ok(Self {
                remote: None,
                _local: Some(claim.acquire(home)?),
            });
        };
        let bin = worker::prepare(home, &host, "reserve", os)?;
        let child = files::ssh(&host)
            .arg(format!("exec {bin} __reserve"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut guard = Self {
            remote: Some(child),
            _local: None,
        };
        let c = guard.remote.as_mut().unwrap();
        writeln!(
            c.stdin.as_mut().unwrap(),
            "{}",
            serde_json::to_string(&claim)?
        )?;
        let mut line = String::new();
        BufReader::new(c.stdout.take().unwrap()).read_line(&mut line)?;
        ensure!(line.trim() == "ready", "no acknowledgement");
        Ok(guard)
    }
}
#[derive(Default)]
pub struct Handoff {
    pending: Option<(String, Receiver<Result<Guard>>)>,
    held: Option<Guard>,
    pub warned: u64,
}
impl Handoff {
    pub fn check(
        &mut self,
        lease: &Lease,
        pool: &Pool,
        job: &Job,
        req: &worker::Request,
        choice: Option<(String, u32)>,
    ) -> Result<bool> {
        let Some((name, threads)) = choice.filter(|(n, _)| Some(n) != job.machine.as_ref()) else {
            self.pending = None;
            return Ok(false);
        };
        if let Some((target, rx)) = &self.pending
            && target == &name
        {
            match rx.try_recv() {
                Ok(Ok(mut guard)) => {
                    self.pending = None;
                    if let Some(child) = guard.remote.as_mut()
                        && child.try_wait()?.is_some()
                    {
                        return Ok(false);
                    }
                    let accepted = lease.change(|s, i| {
                        let j = &s.jobs[i];
                        if !s
                            .mine
                            .get(j.machine.as_ref().unwrap())
                            .is_some_and(|m| m.deadline.is_some())
                            || pool.gone(lease.dir).contains(&name)
                            || s.choose(pool, j).as_ref().map(|v| &v.0) != Some(&name)
                        {
                            return Ok(false);
                        }
                        s.jobs[i].reserved = Some(name);
                        Ok(true)
                    })?;
                    if accepted {
                        self.held = Some(guard)
                    }
                    return Ok(accepted);
                }
                Err(TryRecvError::Empty) => return Ok(false),
                _ => {
                    self.pending = None;
                    lease.change(|s, i| {
                        s.jobs[i].retry_after.insert(name, now() + 5000);
                        Ok(())
                    })?;
                    return Ok(false);
                }
            }
        }
        if pool.gone(lease.dir).contains(&name) {
            return Ok(false);
        }
        let m = &pool.machine[&name];
        let mut target = job.clone();
        target.threads = threads;
        let mut policy = req.policy.clone();
        policy.limits = m.limits.clone();
        (policy.free, policy.rank) = lease.change(|s, _| {
            Ok((
                s.free.as_ref().is_some_and(|(n, _)| n == &name),
                s.jobs
                    .iter()
                    .filter(|j| j.machine.as_ref() == Some(&name) && !j.quick)
                    .count() as u32,
            ))
        })?;
        let claim = Claim {
            key: format!("hold-{}", req.key),
            demand: capacity::Demand::new(m, &target, &name),
            policy,
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some((name, rx));
        let (home, host, os) = (lease.dir.to_owned(), m.ssh.clone(), m.os.clone());
        thread::spawn(move || {
            let _ = tx.send(Guard::get(claim, &home, host, &os));
        });
        Ok(false)
    }
}

// Check worker-side constraints before opening an input transfer. Admission
// is checked again under the worker lock after transport completes.
pub fn check_worker() -> Result<i32> {
    let base = PathBuf::from(env::var_os("HOME").context("missing home")?).join(".cache/cfleet");
    let claim: Claim = serde_json::from_reader(std::io::stdin())?;
    let mut monitor = limits::Monitor::new(&claim.policy, &base)?;
    match monitor.update(false) {
        limits::Decision::Stop => return Ok(251),
        limits::Decision::Wait(reason) if reason != "free disk" => {
            eprintln!("cfleet: waiting for {reason}");
            return Ok(250);
        }
        _ => (),
    }
    Ok(
        if capacity::Permit::reserve(&base, &claim.key, &claim.demand, &claim.policy)?.is_some() {
            0
        } else {
            250
        },
    )
}
pub fn available(host: &str, bin: &str, req: &worker::Request) -> Result<Option<worker::End>> {
    let claim = Claim {
        key: format!("check-{}", req.key),
        demand: req.demand.clone(),
        policy: req.policy.clone(),
    };
    let mut child = files::ssh(host)
        .arg(format!("exec {bin} __check"))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let sent = serde_json::to_writer(child.stdin.take().unwrap(), &claim);
    let output = child.wait_with_output()?;
    let said = String::from_utf8_lossy(&output.stderr)
        .trim_end()
        .to_owned();
    // The same check runs again and again while a job waits.
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let mut last = LAST.lock().unwrap();
    if !said.is_empty() && *last != said {
        eprintln!("{said}");
        *last = said;
    }
    match output.status.code() {
        Some(0) => {
            sent?;
            Ok(None)
        }
        Some(250) => Ok(Some(worker::End::new(250, "held"))),
        Some(251) => Ok(Some(worker::End::new(251, "graphics unavailable"))),
        Some(255) => Err(worker::Offline.into()),
        _ => bail!("worker readiness check failed"),
    }
}
