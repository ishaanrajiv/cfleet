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
    direct_job(
        home,
        pool,
        job,
        env::current_dir()?,
        h.argv,
        Map::new(),
        limits::Policy::default(),
    )
}
pub fn direct(home: &Path, pool: &Pool, q: Direct) -> Result<i32> {
    worker::signals();
    pool.check(&q.machine)?;
    valid(&q.repo)?;
    valid(&q.lane)?;
    let m = &pool.machine[&q.machine];
    ensure!(
        m.enabled && !m.leaves,
        "machine unavailable for direct queue calls"
    );
    let mut vars = Map::new();
    for e in q.env {
        let (k, v) = e.split_once('=').context("use NAME=value")?;
        ensure!(!k.is_empty(), "empty variable");
        vars.insert(k.into(), v.into());
    }
    let cmd = q.command.join(" ");
    let gpu = !q.no_gpu && !classify::compile_only(&cmd);
    let kind = if q.alone {
        "timing"
    } else if gpu {
        "draw"
    } else {
        "cpu"
    };
    let full = format!("{} {:?}", cmd, vars);
    ensure!(
        !m.never
            .as_ref()
            .is_some_and(|r| regex::Regex::new(r).unwrap().is_match(&full))
            && m.may.as_ref().is_none_or(|v| v.iter().any(|x| x == kind)),
        "machine restriction"
    );
    ensure!(!gpu || m.gpu_slots > 0, "no GPU slots");
    let job = Job {
        project: q.repo,
        lane: q.lane,
        label: q.label.unwrap_or_else(|| "queue".into()),
        eligible: vec![q.machine],
        who: q.who.or_else(|| env::var("T3CODE_THREAD_ID").ok()),
        gpu,
        cuda: q.gpu_alone,
        quick: q.quick,
        want: q.threads,
        owner: q.owner,
        alone: q.alone,
        fingerprint: files::hash(cmd.as_bytes()),
        ..Job::new()
    };
    let policy = limits::Policy {
        quick: q.quick,
        when_away: q.when_away,
        lid_ok: q.lid_ok,
        normal: q.priority == "normal",
        playing: q.pause_rule,
        limit: if q.quick {
            Some(q.limit.unwrap_or(20).min(20))
        } else {
            q.limit
        },
        gpu,
        ..Default::default()
    };
    direct_job(
        home,
        pool,
        job,
        q.dir,
        vec!["sh".into(), "-c".into(), cmd],
        vars,
        policy,
    )
}
fn direct_job(
    home: &Path,
    pool: &Pool,
    job: Job,
    path: PathBuf,
    argv: Vec<String>,
    env: Map<String, String>,
    mut policy: limits::Policy,
) -> Result<i32> {
    let lease = Lease::join(home, job)?;
    while let Some(job) = wait(&lease, pool)? {
        let name = job.machine.as_ref().unwrap();
        let machine = &pool.machine[name];
        let key = format!("{}-{}", job.id, job.attempt);
        let mirror = if job.here {
            key.clone()
        } else {
            files::hash(path.as_os_str().as_encoded_bytes())
        };
        let host = machine.ssh.as_deref();
        let bin = host
            .map(|h| worker::prepare(home, h, &mirror, &machine.os))
            .transpose()?;
        policy.limits = machine.limits.clone();
        policy.free = lease.change(|s, _| Ok(s.free.as_ref().is_some_and(|(k, _)| k == name)))?;
        let req = Request {
            policy: policy.clone(),
            demand: capacity::Demand::new(machine, &job, name),
            here: job.here,
            direct: Some(path.clone()),
            seed: None,
            prefix: String::new(),
            argv: argv
                .iter()
                .map(|s| s.replace("{threads}", &job.threads.to_string()))
                .collect(),
            env: env.clone(),
            machine: name.clone(),
            threads: job.threads,
            key: key.clone(),
            mirror,
            all: false,
        };
        let status = worker::remote(host.zip(bin.as_deref()), &req, || pulse(&lease, pool, None))?;
        let result = home.join("results").join(&key);
        let end: End = if let Some(h) = host {
            let r = files::ssh(h)
                .arg(format!(
                    "cat .cache/cfleet/results/{key}/end.json && rm -rf .cache/cfleet/results/{key}"
                ))
                .output()?;
            serde_json::from_slice(&r.stdout)
                .unwrap_or_else(|_| End::new(status, "connection lost"))
        } else {
            let data = fs::read(result.join("end.json"))?;
            fs::remove_dir_all(&result)?;
            serde_json::from_slice(&data)?
        };
        let ended = now();
        lease.record(Record {
            run_ms: ended.saturating_sub(job.started.unwrap()),
            job: job.clone(),
            ended,
            peak_mb: end.peak_mb,
            cpu_ms: end.cpu_ms,
            paused_ms: end.paused_ms,
            reading: end.reading,
            how: end.how.clone(),
            code: end.code,
            sent_bytes: 0,
            send_ms: 0,
            fetch_ms: 0,
        })?;
        if worker::cancelled() {
            return Ok(130);
        }
        if end.how != "held" {
            return Ok(end.code);
        }
        lease.change(|s, i| {
            let j = &mut s.jobs[i];
            j.machine = None;
            j.started = None;
            j.attempt_queued = now();
            j.retry_after.insert(name.clone(), now() + 1000);
            Ok(())
        })?;
    }
    Ok(130)
}
struct Work<'a> {
    home: &'a Path,
    pool: &'a Pool,
    root: &'a Path,
    stage: &'a Path,
    task: &'a Task,
    env: Map<String, String>,
    mirror: String,
    project: Project,
    prefix: String,
}
impl Work<'_> {
    fn stopped_before_start(&self, j: &Job, lease: &Lease, send_ms: u64) -> Result<End> {
        let end = End::new(250, "stopped");
        lease.record(Record {
            job: j.clone(),
            ended: now(),
            peak_mb: end.peak_mb,
            cpu_ms: end.cpu_ms,
            paused_ms: end.paused_ms,
            reading: end.reading.clone(),
            how: end.how.clone(),
            code: end.code,
            run_ms: 0,
            sent_bytes: 0,
            send_ms,
            fetch_ms: 0,
        })?;
        Ok(end)
    }
    fn send(&self, host: Option<&str>, os: &str, key: &str) -> Result<(Option<String>, u64)> {
        if self.task.quick {
            return host
                .map(|h| worker::prepare(self.home, h, &self.mirror, os))
                .transpose()
                .map(|bin| (bin, 0));
        }
        let (bin, dest) = if let Some(host) = host {
            let bin = worker::prepare(self.home, host, &self.mirror, os)?;
            (Some(bin), format!("{host}:.cache/cfleet/incoming/{key}/"))
        } else {
            let dir = self.home.join("incoming").join(key);
            mkdir(&dir)?;
            (None, dir.to_str().context("invalid path")?.to_owned())
        };
        let sent = files::sync(
            &format!("{}/", self.stage.display()),
            &dest,
            Some(&self.mirror),
        )?;
        Ok((bin, sent))
    }
    fn attempt(&self, lease: &Lease, j: &Job, log: &[Record]) -> Result<End> {
        let name = j.machine.as_ref().unwrap();
        let host = self.pool.machine[name].ssh.as_deref();
        let start = now();
        let key = format!("{}-{}", j.id, j.attempt);
        let machine = &self.pool.machine[name];
        let uploaded = self.send(host, &machine.os, &key);
        let sent_bytes = uploaded.as_ref().map_or(0, |v| v.1);
        let sent = now();
        let mut ran = 0;
        let mut fetched = 0;
        let end = match uploaded {
            Err(e) => {
                eprintln!("cfleet: {name}: {e:#}");
                End::new(253, "not sent")
            }
            Ok((bin, _)) => {
                let (free, rank) = lease.change(|s, i| {
                    Ok((
                        s.free.as_ref().is_some_and(|(k, _)| k == name),
                        s.jobs[..i]
                            .iter()
                            .filter(|o| o.machine.as_ref() == Some(name) && !o.quick)
                            .count() as u32,
                    ))
                })?;
                let t = self.task;
                let req = Request {
                    key: key.clone(),
                    prefix: self.prefix.clone(),
                    direct: None,
                    here: false,
                    seed: self.project.seed.clone(),
                    demand: capacity::Demand::new(machine, j, name),
                    policy: limits::Policy {
                        quick: t.quick,
                        away: t.away,
                        when_away: t.when_away,
                        lid_ok: t.lid_ok,
                        normal: t.priority == "normal",
                        limits: machine.limits.clone(),
                        free,
                        rank,
                        gpu: j.gpu,
                        wait_ms: now().saturating_sub(j.queued),
                        playing: self.project.playing.clone(),
                        limit: if t.quick {
                            Some(t.limit.unwrap_or(20).min(20))
                        } else {
                            t.limit
                        },
                    },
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
                if j.gpu
                    && !j.quick
                    && let Err(e) = files::assets(self.home, &self.project, machine, false)
                {
                    eprintln!("cfleet: {e}")
                }
                let estimate = usual(log, j, name);
                let beat = || pulse(lease, self.pool, estimate);
                let done = if beat()?.stop || worker::cancelled() {
                    return self.stopped_before_start(j, lease, sent.saturating_sub(start));
                } else {
                    worker::remote(host.zip(bin.as_deref()), &req, beat)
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
                if j.gpu
                    && !j.quick
                    && let Err(e) = files::assets(self.home, &self.project, machine, true)
                {
                    eprintln!("cfleet: {e}")
                }
                fetched = now().saturating_sub(before);
                result.unwrap_or_else(|| {
                    let code = done.unwrap_or(255);
                    // A failure of the file channel says nothing about whether
                    // the command ran. Read the independent completion record.
                    let marker = receipt.outcome(self.home, machine);
                    if let Some(marker) = marker {
                        return End {
                            code: if marker.code == 0 { 252 } else { marker.code },
                            how: "not fetched".into(),
                            ..marker
                        };
                    }
                    if code == 255 && machine.leaves {
                        End::new(255, "lost")
                    } else {
                        End::new(
                            if code == 0 || code == 255 { 252 } else { code },
                            "not fetched",
                        )
                    }
                })
            }
        };
        lease.record(Record {
            job: j.clone(),
            ended: now(),
            peak_mb: end.peak_mb,
            cpu_ms: end.cpu_ms,
            paused_ms: end.paused_ms,
            reading: end.reading.clone(),
            how: end.how.clone(),
            code: end.code,
            run_ms: ran,
            sent_bytes,
            send_ms: sent.saturating_sub(start),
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
    let Placement {
        eligible,
        reasons,
        gpu,
        cuda,
    } = project.eligible(pool, &t, mac)?;
    let mut j = Job {
        project: project.name.clone(),
        lane: t.lane.clone(),
        label: t.lane.clone(),
        eligible,
        want: t.threads,
        gpu,
        cuda,
        quick: t.quick,
        owner: t.owner,
        alone: t.alone,
        why: t.why.clone(),
        fingerprint: files::hash(&serde_json::to_vec(&(&t.command, &project.env))?),
        ..Job::new()
    };
    let log = edit(home, |_| read_log(home))?;
    j.family = history::family(&t.command);
    j.estimates = j
        .eligible
        .iter()
        .map(|n| (n.clone(), history::estimate(&log, &j, n)))
        .collect();
    if mac
        && let Some(last) = log.iter().rev().find(|r| {
            r.job.project == j.project
                && r.job.lane == j.lane
                && r.how == "passed"
                && now().saturating_sub(r.ended) < 1_800_000
        })
    {
        j.eligible
            .sort_by_key(|n| Some(n) != last.job.machine.as_ref());
    }
    if plan {
        let prediction = edit(home, |s| Ok(history::placement(s, pool, &j, &reasons)))?;
        output(prediction, as_json);
        return Ok(if j.eligible.is_empty() { 1 } else { 0 });
    }
    ensure!(!j.eligible.is_empty(), "no eligible machines: {reasons:?}");
    let tmp = tempfile::tempdir_in(home)?;
    let stage = tmp.path().join("snapshot");
    if t.quick {
        mkdir(&stage)?;
    } else if let Some(path) = &t.from {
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
    let inputs = files::tree(&stage)?;
    j.files = files::hash(&serde_json::to_vec(&inputs)?);
    for rel in inputs.keys() {
        j.input_bytes += fs::symlink_metadata(stage.join(rel))?.len();
    }

    let prefix = files::hash(j.project.as_bytes())[..20].to_owned();
    let mirror = format!("{prefix}-{}", &files::hash(j.lane.as_bytes())[..20]);
    if let Some(seed) = &project.seed {
        files::safe_folder(seed)?;
    }
    let work = Work {
        home,
        pool,
        root: &root,
        stage: &stage,
        task: &t,
        env: std::mem::take(&mut project.env),
        project,
        prefix,
        mirror,
    };
    let lease = Lease::join(home, j)?;
    let mut failed = 0;
    while let Some(job) = wait(&lease, pool)? {
        let end = work.attempt(&lease, &job, &log)?;
        if worker::cancelled() {
            return Ok(130);
        }
        if end.how == "lost" {
            // With no completion acknowledgement the old worker can still
            // be alive. Wait beyond its heartbeat timeout before re-admitting.
            let until = std::time::Instant::now() + Duration::from_secs(24);
            eprintln!("cfleet: worker disconnected; waiting for the previous lease to expire");
            while std::time::Instant::now() < until {
                if worker::cancelled() {
                    return Ok(130);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        match end.how.as_str() {
            "not sent" => {
                failed += 1;
                if failed >= 3 {
                    return Ok(253);
                }
            }
            "stopped" | "held" | "lost" => (),
            "graphics unavailable" if job.eligible.len() > 1 => (),
            _ => return Ok(end.code),
        }
        lease.change(|s, i| {
            let j = &mut s.jobs[i];
            let old = j.machine.take().unwrap();
            if end.how == "held" || end.how == "graphics unavailable" {
                j.retry_after.insert(old, now() + 1500);
            } else if end.how == "lost" {
                j.retry_after.insert(old, now() + 60_000);
            } else if end.how == "not sent" {
                j.retry_after.insert(old, now() + 1000);
            }
            j.started = None;
            j.attempt_queued = now();
            if let Some(n) = j.reserved.clone() {
                j.eligible.sort_by_key(|k| k != &n)
            }
            Ok(())
        })?;
    }
    Ok(130)
}
