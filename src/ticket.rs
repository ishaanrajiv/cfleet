// A worker-side "here" command keeps its cwd, stdin and process group on
// that worker. Only scheduling metadata travels to the coordinator.
use crate::*;
use std::{
    io::BufReader,
    process::{Child, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Instant,
};
use worker::{End, Pulse};

#[derive(Serialize, Deserialize)]
struct Update {
    threads: u32, // zero while queued
    pulse: Pulse,
}

pub fn serve(home: &Path, pool: &Pool) -> Result<i32> {
    ensure!(pool.coordinator.is_none(), "expected the pool coordinator");
    let mut lines = BufReader::new(std::io::stdin()).lines();
    let request: Job = serde_json::from_str(&lines.next().context("missing job")??)?;
    let name = request.machine.context("missing worker name")?;
    pool.check(&name)?;
    let machine = &pool.machine[&name];
    ensure!(
        machine.enabled && machine.ssh.is_some(),
        "worker disabled or local"
    );
    ensure!(!request.gpu || machine.gpu_slots > 0, "no GPU slots");
    valid(&request.project)?;
    let job = Job {
        project: request.project,
        lane: "here".into(),
        label: request.label,
        eligible: vec![name.clone()],
        want: request.threads,
        here: true,
        gpu: request.gpu,
        alone: request.alone,
        quick: request.quick,
        owner: request.owner,
        allowed: request.allowed,
        who: request.who,
        fingerprint: request.fingerprint,
        ..Job::new()
    };
    let lease = Lease::join(home, job)?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(Ok(line)) = lines.next()
            && let Ok(end) = serde_json::from_str::<End>(&line)
        {
            let _ = tx.send(end);
        }
    });
    let mut admitted = None;
    loop {
        if admitted.is_none() {
            admitted = lease.change(|s, i| Ok(s.admit(pool, i)))?;
        }
        let msg = lease.observe(|s, i| {
            let j = &s.jobs[i];
            let deadline = s
                .mine
                .get(&name)
                .and_then(|h| h.deadline)
                .filter(|_| !j.quick)
                .filter(|d| j.grant.as_ref() != Some(&name) || *d > j.queued);
            let remaining = deadline.map(|d| d.saturating_sub(now()));
            Ok(Update {
                threads: j.threads,
                pulse: Pulse {
                    remaining_ms: remaining,
                    stop: remaining == Some(0),
                    disconnected: false,
                    free: s.free.as_ref().is_some_and(|(k, _)| k == &name),
                    rank: s
                        .jobs
                        .iter()
                        .filter(|o| {
                            o.machine.as_ref() == Some(&name)
                                && !o.quick
                                && (o.started, &o.id) < (j.started, &j.id)
                        })
                        .count() as u32,
                },
            })
        })?;
        writeln!(std::io::stdout(), "{}", serde_json::to_string(&msg)?)?;
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(end) => {
                let job = admitted.context("completion before admission")?;
                lease.record(run::direct_record(job, &end))?;
                return Ok(0);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
}

pub struct Ticket {
    child: Child,
    rx: Receiver<(Instant, Update)>,
    latest: (Instant, Update),
}
impl Ticket {
    pub fn acquire(host: &str, job: &mut Job) -> Result<Option<Self>> {
        let mut child = files::ssh_alone(host)
            .arg("exec .local/bin/cfleet __ticket")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Some(next) = line.ok().and_then(|s| serde_json::from_str(&s).ok()) else {
                    break;
                };
                if tx.send((Instant::now(), next)).is_err() {
                    break;
                }
            }
        });
        let mut session = Self {
            child,
            rx,
            latest: (
                Instant::now(),
                Update {
                    threads: 0,
                    pulse: Pulse::default(),
                },
            ),
        };
        // ssh may have given up already. How it ended says why, below.
        let _ = writeln!(
            session.child.stdin.as_mut().unwrap(),
            "{}",
            serde_json::to_string(&job)?
        );
        while session.latest.1.threads == 0 {
            if worker::cancelled() {
                return Ok(None);
            }
            match session.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(sample) => session.latest = sample,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if session.child.wait()?.code() == Some(255) {
                        return Ok(None);
                    }
                    bail!("coordinator refused the job");
                }
                Err(mpsc::RecvTimeoutError::Timeout)
                    if session.latest.0.elapsed().as_secs() >= 20 =>
                {
                    return Ok(None);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
        job.threads = job.threads.min(session.latest.1.threads);
        Ok(Some(session))
    }
    pub fn apply(&mut self, p: &mut Pulse) {
        loop {
            match self.rx.try_recv() {
                Ok(sample) => self.latest = sample,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    p.stop = true;
                    return;
                }
            }
        }
        let age = self.latest.0.elapsed();
        let control = &self.latest.1.pulse;
        p.free = control.free;
        p.rank = p.rank.max(control.rank);
        if let Some(d) = control.remaining_ms {
            let left = d.saturating_sub(age.as_millis() as u64);
            p.remaining_ms = Some(p.remaining_ms.unwrap_or(left).min(left));
            p.stop |= left == 0;
        }
        p.stop |= control.stop || age.as_secs() >= 20;
    }
    pub fn finish(mut self, end: &End) -> Result<()> {
        let mut stdin = self.child.stdin.take().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(end)?)?;
        drop(stdin);
        ensure!(
            self.child.wait()?.success(),
            "coordinator could not record completion"
        );
        Ok(())
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
