use crate::*;
use worker::{End, Pulse, Request};
fn wait(lease: &Lease, pool: &Pool) -> Result<Option<Job>> {
    loop {
        if worker::cancelled() {
            return Ok(None);
        }
        if let Some(j) = lease.change(|s, i| Ok(s.admit(pool, i)))? {
            return Ok(Some(j));
        }
        thread::sleep(Duration::from_millis(100));
    }
}
fn pulse(lease: &Lease, pool: &Pool, estimate: Option<u64>) -> Result<Pulse> {
    lease.change(|s, i| {
        let j = &s.jobs[i];
        let name = j.machine.as_ref().unwrap();
        let deadline = s.mine.get(name).and_then(|h| h.deadline);
        let remaining = deadline.map(|d| d.saturating_sub(now()));
        let ran = now().saturating_sub(j.started.unwrap());
        let mut stop = remaining == Some(0);
        if let (Some(left), Some(expected)) = (remaining, estimate)
            && !j.here
            && expected > ran + left
            && let Some((other, _)) = s.choose(pool, j)
        {
            s.jobs[i].reserved = Some(other);
            stop = true;
        }
        Ok(Pulse {
            stop,
            remaining_ms: remaining,
        })
    })
}
pub fn here(home: &Path, pool: &Pool, h: Here) -> Result<i32> {
    worker::signals();
    ensure!(pool.machine[&pool.local].enabled, "local disabled");
    let job = Job {
        project: "here".into(),
        lane: "here".into(),
        label: h.what.unwrap_or_else(|| h.argv[0].clone()),
        eligible: vec![pool.local.clone()],
        want: h.threads,
        here: true,
        owner: h.owner,
        alone: h.alone,
        fingerprint: files::hash(&serde_json::to_vec(&h.argv)?),
        ..Job::new()
    };
    let lease = Lease::join(home, job)?;
    let Some(job) = wait(&lease, pool)? else {
        return Ok(130);
    };
    let req = Request {
        argv: h
            .argv
            .iter()
            .map(|s| s.replace("{threads}", &job.threads.to_string()))
            .collect(),
        env: Map::new(),
        machine: pool.local.clone(),
        threads: job.threads,
        key: String::new(),
        mirror: String::new(),
        all: false,
    };
    let end = worker::execute(&req, &env::current_dir()?, true, || {
        Ok(pulse(&lease, pool, None)?.stop)
    })?;
    let ended = now();
    lease.record(Record {
        run_ms: ended.saturating_sub(job.started.unwrap()),
        job,
        ended,
        how: end.how,
        code: end.code,
        send_ms: 0,
        fetch_ms: 0,
    })?;
    Ok(end.code)
}
struct Work<'a> {
    home: &'a Path,
    pool: &'a Pool,
    root: &'a Path,
    stage: &'a Path,
    task: &'a Task,
    env: Map<String, String>,
    mirror: String,
}
impl Work<'_> {
    fn stopped_before_start(&self, j: &Job, lease: &Lease, send_ms: u64) -> Result<End> {
        let end = End::new(250, "stopped");
        lease.record(Record {
            job: j.clone(),
            ended: now(),
            how: end.how.clone(),
            code: end.code,
            run_ms: 0,
            send_ms,
            fetch_ms: 0,
        })?;
        Ok(end)
    }
    fn send(&self, host: Option<&str>, os: &str) -> Result<Option<String>> {
        let (bin, dest) = if let Some(host) = host {
            let bin = worker::prepare(self.home, host, &self.mirror, os)?;
            (
                Some(bin),
                format!("{host}:.cache/cfleet/mirrors/{}/", self.mirror),
            )
        } else {
            let dir = self.home.join("mirrors").join(&self.mirror);
            mkdir(&dir)?;
            (None, dir.to_str().context("invalid path")?.to_owned())
        };
        files::sync(&format!("{}/", self.stage.display()), &dest, true)?;
        Ok(bin)
    }
    fn attempt(&self, lease: &Lease, j: &Job, log: &[Record]) -> Result<End> {
        let name = j.machine.as_ref().unwrap();
        let host = self.pool.machine[name].ssh.as_deref();
        let start = now();
        let uploaded = self.send(host, &self.pool.machine[name].os);
        let sent = now();
        let mut ran = 0;
        let mut fetched = 0;
        let end = match uploaded {
            Err(e) => {
                eprintln!("cfleet: {name}: {e:#}");
                End::new(253, "not sent")
            }
            Ok(bin) => {
                let key = format!("{}-{}", j.id, j.attempt);
                let req = Request {
                    key: key.clone(),
                    machine: name.clone(),
                    mirror: self.mirror.clone(),
                    threads: j.threads,
                    env: self.env.clone(),
                    all: self.task.fetch.is_some(),
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        self.task
                            .command
                            .replace("{threads}", &j.threads.to_string()),
                    ],
                };
                let estimate = usual(log, j, name);
                let beat = || pulse(lease, self.pool, estimate);
                let done = if beat()?.stop || worker::cancelled() {
                    return self.stopped_before_start(j, lease, sent.saturating_sub(start));
                } else if let (Some(h), Some(b)) = (host, bin) {
                    worker::remote(h, &b, &req, beat)
                } else {
                    worker::mirrored(self.home, &req, || Ok(beat()?.stop)).map(|_| ())
                };
                ran = now().saturating_sub(sent);
                if let Err(e) = &done {
                    eprintln!("cfleet: {name}: {e:#}")
                }
                let receipt = files::Receipt {
                    key,
                    project: j.project.clone(),
                    lane: j.lane.clone(),
                    machine: name.clone(),
                    started: start,
                };
                mkdir(&self.home.join("pending"))?;
                save(&receipt.path(self.home), &receipt)?;
                let before = now();
                let mut result = None;
                for i in 0..3 {
                    match receipt.get(self.home, self.pool, self.root) {
                        Ok(end) => {
                            result = Some(end);
                            break;
                        }
                        Err(e) => {
                            if i == 2 {
                                eprintln!("cfleet: {e:#}; retry with cfleet fetch {}", j.lane)
                            } else {
                                thread::sleep(Duration::from_millis(150))
                            }
                        }
                    }
                }
                fetched = now().saturating_sub(before);
                result.unwrap_or_else(|| End::new(252, "not fetched"))
            }
        };
        lease.record(Record {
            job: j.clone(),
            ended: now(),
            how: end.how.clone(),
            code: end.code,
            run_ms: ran,
            send_ms: sent - start,
            fetch_ms: fetched,
        })?;
        Ok(end)
    }
}
pub fn task(
    home: &Path,
    pool: &Pool,
    t: Task,
    mac: bool,
    plan: bool,
    as_json: bool,
) -> Result<i32> {
    worker::signals();
    let (root, mut project) = Project::load(t.root.as_deref())?;

    ensure!(t.threads > 0, "threads must be positive");
    for pair in &t.env {
        let (k, v) = pair.split_once('=').context("use --env NAME=VALUE")?;
        project.env.insert(k.into(), v.into());
    }
    for k in project.env.keys() {
        ensure!(
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid variable name"
        )
    }
    let (eligible, reasons, gpu) = project.eligible(pool, &t, mac)?;
    let mut j = Job {
        project: project.name.clone(),
        lane: t.lane.clone(),
        label: t.lane.clone(),
        eligible,
        want: t.threads,
        gpu,
        cuda: t.cuda,
        owner: t.owner,
        alone: t.alone,
        why: t.why.clone(),
        fingerprint: files::hash(&serde_json::to_vec(&(&t.command, &project.env))?),
        ..Job::new()
    };
    let log = edit(home, |_| read_log(home))?;
    if plan {
        let prediction = edit(home, |s| {
            let usual: Map<_, _> = j.eligible.iter().map(|n| (n, usual(&log, &j, n))).collect();
            Ok(
                json!({"eligible":j.eligible,"excluded":reasons,"machine":s.choose(pool,&j).map(|v|v.0),"mine":s.mine,"avoid":s.avoid.get(&j.project),"usual_ms":usual,"remote_probed":false}),
            )
        })?;
        output(prediction, as_json);
        return Ok(if j.eligible.is_empty() { 1 } else { 0 });
    }
    ensure!(!j.eligible.is_empty(), "no eligible machines: {reasons:?}");
    let tmp = tempfile::tempdir_in(home)?;
    let stage = tmp.path().join("snapshot");
    if let Some(path) = &t.from {
        files::snapshot(
            &path.canonicalize()?,
            &Project {
                skip: project.skip.clone(),
                ..Default::default()
            },
            &t.lane,
            &[],
            &stage,
        )?
    } else {
        files::snapshot(&root, &project, &t.lane, &t.also, &stage)?
    }
    j.files = files::hash(&serde_json::to_vec(&files::tree(&stage)?)?);
    let mirror = files::hash(&serde_json::to_vec(&(&j.project, &j.lane))?);
    let work = Work {
        home,
        pool,
        root: &root,
        stage: &stage,
        task: &t,
        env: project.env,
        mirror,
    };
    let lease = Lease::join(home, j)?;
    let mut failed = 0;
    while let Some(job) = wait(&lease, pool)? {
        let end = work.attempt(&lease, &job, &log)?;
        if worker::cancelled() {
            return Ok(130);
        }
        match end.how.as_str() {
            "not sent" => {
                failed += 1;
                if failed >= 3 {
                    return Ok(253);
                }
            }
            "stopped" => (),
            _ => return Ok(end.code),
        }
        lease.change(|s, i| {
            let j = &mut s.jobs[i];
            let old = j.machine.take().unwrap();
            if end.how == "not sent" {
                j.retry_after.insert(old, now() + 1000);
            }
            j.started = None;
            if let Some(n) = j.reserved.clone() {
                j.eligible.sort_by_key(|k| k != &n)
            }
            Ok(())
        })?;
    }
    Ok(130)
}
