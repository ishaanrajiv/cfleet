use crate::*;
use worker::{End, Pulse, Request};
fn wait(lease: &Lease, pool: &Pool) -> Result<Option<Job>> {
    let mut backoff = 70u64;
    let mut last = std::time::Instant::now() - Duration::from_secs(2);
    let mut report = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if worker::cancelled() {
            return Ok(None);
        }
        // Many wait and few start. Look at the published state first and take
        // the lock only for a turn, or now and then to clear away dead callers.
        let turn = last.elapsed().as_secs() >= 2
            || lease.observe(|s, i| {
                Ok(s.jobs[i].reserved.is_some() || s.choose(pool, &s.jobs[i]).is_some())
            })?;
        if turn {
            if let Some(j) = lease.admit(pool)? {
                return Ok(Some(j));
            }
            last = std::time::Instant::now();
        }
        if std::time::Instant::now() >= report {
            let gone = pool.gone(lease.dir);
            let reasons = lease.observe(|s, i| {
                let job = &s.jobs[i];
                Ok(job
                    .eligible
                    .iter()
                    .map(|name| {
                        let reason = if gone.contains(name) {
                            "disabled"
                        } else if s.blocked(job, name) {
                            "reserved by owner"
                        } else if s.dropping(name).is_some() {
                            "its connection keeps dropping"
                        } else if job.retry_after.get(name).is_some_and(|at| *at > now()) {
                            "retry pending"
                        } else if !s.preferred(job).contains(name) {
                            "another machine preferred"
                        } else {
                            "waiting for a slot"
                        };
                        format!("{name} ({reason})")
                    })
                    .collect::<Vec<_>>()
                    .join(", "))
            })?;
            eprintln!("cfleet: waiting for {reasons}");
            report = std::time::Instant::now() + Duration::from_secs(60);
        }
        thread::sleep(Duration::from_millis(backoff));
        backoff = (backoff + 20).min(350);
    }
}
fn pulse(
    lease: &Lease,
    pool: &Pool,
    estimate: Option<u64>,
    req: &Request,
    job: &Job,
    handoff: &mut handoff::Handoff,
) -> Result<Pulse> {
    let (mut pulse, choice) = lease.observe(|s, i| {
        let j = &s.jobs[i];
        let name = j.machine.as_ref().unwrap();
        let deadline = s
            .mine
            .get(name)
            .and_then(|h| h.deadline)
            .filter(|_| !j.quick)
            .filter(|d| j.grant.as_ref() != Some(name) || *d > j.queued);
        let remaining = deadline.map(|d| d.saturating_sub(now()));
        let ran = now().saturating_sub(j.started.unwrap());
        let free = s.free.as_ref().is_some_and(|(n, _)| n == name);
        let rank = s
            .jobs
            .iter()
            .filter(|o| {
                o.machine.as_ref() == Some(name)
                    && !o.quick
                    && (o.started, &o.id) < (j.started, &j.id)
            })
            .count() as u32;
        if ran / 600_000 > handoff.warned {
            handoff.warned = ran / 600_000;
            eprintln!(
                "cfleet: {}/{} has run for {} minutes on {name}, in a place others may wait for",
                j.project,
                j.lane,
                ran / 60_000
            );
            if let Some((other, _)) = s.choose(pool, j)
                && let Some(faster) = j.estimates.get(&other).and_then(|e| e.usual_ms)
                && faster < estimate.unwrap_or(ran)
            {
                eprintln!(
                    "cfleet: {other} has room and typically finishes this work in {}s",
                    faster.div_ceil(1000)
                );
            }
        }
        let choice = if let (Some(left), Some(expected)) = (remaining, estimate)
            && !j.here
            && left > 0
            && expected > ran + left
        {
            s.choose(pool, j)
        } else {
            None
        };
        Ok((
            Pulse {
                free,
                rank,
                stop: remaining == Some(0),
                disconnected: false,
                remaining_ms: remaining,
            },
            choice,
        ))
    })?;
    if !pulse.stop && handoff.check(lease, pool, job, req, choice)? {
        pulse.stop = true;
    }
    Ok(pulse)
}
fn quick(asked: bool, command: &str) -> bool {
    let heavy = asked && classify::heavy(command);
    if heavy {
        eprintln!(
            "cfleet: that builds, tests or draws, so it takes a turn and a slot like any other job"
        );
    }
    asked && !heavy
}
pub fn here(home: &Path, pool: &Pool, h: Here) -> Result<i32> {
    worker::signals();
    ensure!(pool.machine[&pool.local].enabled, "local disabled");
    let project = Project::load(None).ok().map(|(_, p)| p);
    let name = h.project.unwrap_or_else(|| {
        project
            .as_ref()
            .map_or_else(|| "here".into(), |p| p.name.clone())
    });
    valid(&name)?;
    let cmd = h.argv.join(" ");
    let quick = quick(h.quick, &cmd);
    let gpu = h.kind.as_deref() == Some("gpu")
        || (!h.no_gpu
            && h.kind.is_none()
            && pool.machine[&pool.local].os == "macos"
            && !classify::compile_only(&cmd)
            && project
                .as_ref()
                .and_then(|p| p.draws.as_ref())
                .is_some_and(|r| regex::Regex::new(r).unwrap().is_match(&cmd)));
    ensure!(
        !gpu || pool.machine[&pool.local].gpu_slots > 0,
        "no GPU slots"
    );
    let job = Job {
        project: name,
        gpu,
        quick,
        lane: "here".into(),
        label: h.what.unwrap_or_else(|| h.argv[0].clone()),
        eligible: vec![pool.local.clone()],
        want: h.threads,
        here: true,
        who: submitter(h.who),
        owner: h.owner,
        allowed: h.allowed,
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
        project.as_ref().map(|p| p.env.clone()).unwrap_or_default(),
        limits::Policy {
            old_locks: project.as_ref().and_then(|p| p.old_locks.clone()),
            playing: project.and_then(|p| p.playing),
            worker_account: pool.coordinator.is_some(),
            gpu,
            quick,
            lid_ok: h.lid_ok,
            memory_gb: h.memory,
            when_away: h.when_away,
            normal: h.priority == "normal",
            limit: quick.then_some(20),
            ..Default::default()
        },
    )
}
pub fn direct(home: &Path, pool: &Pool, mut q: Direct) -> Result<i32> {
    worker::signals();
    q.quick = quick(q.quick, &q.command.join(" "));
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
    let gpu = q.gpu_alone || (!q.no_gpu && !classify::compile_only(&cmd));
    // One argument is a command for the shell. Of several, each stays itself.
    let line = match &q.command[..] {
        [one] => one.clone(),
        words => shlex::try_join(words.iter().map(String::as_str))?,
    };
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
        who: submitter(q.who),
        gpu,
        cuda: q.gpu_alone,
        quick: q.quick,
        want: q.threads,
        owner: q.owner,
        allowed: q.allowed,
        alone: q.alone,
        fingerprint: files::hash(line.as_bytes()),
        ..Job::new()
    };
    let policy = limits::Policy {
        quick: q.quick,
        when_away: q.when_away,
        lid_ok: q.lid_ok,
        memory_gb: q.memory,
        normal: q.priority == "normal",
        playing: q.pause_rule,
        old_locks: q.old_locks,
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
        vec!["sh".into(), "-c".into(), line],
        vars,
        policy,
    )
}
pub fn direct_record(job: Job, end: &End) -> Record {
    let ended = now();
    Record {
        run_ms: ended.saturating_sub(job.started.unwrap()),
        job,
        ended,
        peak_mb: end.peak_mb,
        cpu_ms: end.cpu_ms,
        simulators: end.simulators,
        others: end.others,
        paused_ms: end.paused_ms,
        reading: end.reading.clone(),
        how: end.how.clone(),
        code: end.code,
        sent_bytes: 0,
        send_ms: 0,
        fetch_ms: 0,
    }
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
    // Join the central queue before taking any local slots. Otherwise
    // waiters on an owner reservation can block the one allowed command.
    let mut job = job;
    let mut ticket = if job.here
        && let Some(host) = &pool.coordinator
    {
        let local = &pool.machine[&pool.local];
        let mut request = job.clone();
        request.machine = Some(pool.local.clone());
        request.threads = job
            .want
            .min(local.threads)
            .min(local.most.unwrap_or(local.threads));
        let Some(ticket) = ticket::Ticket::acquire(host, &mut request)? else {
            if worker::cancelled() {
                return Ok(worker::cancel_code());
            }
            fault("coordinator unavailable. No local work started.");
            return Ok(75);
        };
        job.allowed = None;
        job.want = request.threads;
        Some(ticket)
    } else {
        None
    };
    // It waits for the folder's lock, which a job around it may have.
    let here = pool.machine[&job.eligible[0]].ssh.is_none();
    let held = if here { queue::held(home) } else { vec![] };
    // A link may lead elsewhere by the time the job starts.
    let path = match path.canonicalize() {
        Ok(real) if here && !job.here => real,
        _ => path,
    };
    if here && !job.here && !job.quick && !held.is_empty() && path.is_dir() {
        let mut lanes = held.clone();
        lanes.push(files::folder_lock(home, &path)?);
        job.inner.insert(job.id.clone(), lanes);
    }
    let held: String = held.iter().map(|l| format!(":{l}")).collect();
    let lease = Lease::join(home, job)?;
    while let Some(job) = wait(&lease, pool)? {
        let name = job.machine.as_ref().unwrap();
        let machine = &pool.machine[name];
        let key = format!("{}-{}", job.id, job.attempt);
        let mirror = key.clone();
        let host = machine.ssh.as_deref();
        let bin = match host
            .map(|h| worker::prepare(home, h, &mirror, &machine.os))
            .transpose()
        {
            Err(e) if e.is::<worker::Offline>() => return Ok(75),
            other => other?,
        };
        policy.project = job.project.clone();
        policy.limits = machine.limits.clone();
        policy.free = lease.change(|s, _| Ok(s.free.as_ref().is_some_and(|(k, _)| k == name)))?;
        if let Some(session) = &mut ticket {
            let mut control = Pulse::default();
            session.apply(&mut control);
            if control.stop {
                if let Some(session) = ticket.take() {
                    let _ = session.finish(&End::new(250, "stopped"));
                }
                return Ok(250);
            }
            policy.free = control.free;
            policy.rank = control.rank;
        }
        let req = Request {
            policy: policy.clone(),
            demand: capacity::Demand::new(machine, &job, name),
            here: job.here,
            direct: Some(path.clone()),
            seed: None,
            keep: vec![],
            prefix: String::new(),
            folder: None,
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
            held: held.clone(),
        };
        let mut handoff = handoff::Handoff::default();
        let tail = tail::Tail::new(pool);
        let status = worker::remote(host.zip(bin.as_deref()), &req, tail.as_ref(), || {
            let mut p = pulse(&lease, pool, None, &req, &job, &mut handoff)?;
            if let Some(ticket) = &mut ticket {
                ticket.apply(&mut p)
            }
            Ok(p)
        })?;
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
        if end.how != "held"
            && let Some(session) = ticket.take()
            && let Err(e) = session.finish(&end)
        {
            fault(&format!("coordinator receipt unavailable ({e:#})"))
        }
        if end.how != "held" {
            lease.record(direct_record(job.clone(), &end))?;
            if let Some(tail) = &tail {
                tail.keep(home, &job, &end.how)
            }
        }
        if worker::cancelled() {
            return Ok(worker::cancel_code());
        }
        if host.is_some() && matches!(end.how.as_str(), "connection lost" | "disconnected") {
            lease.change(|s, _| Ok(s.dropped(name)))?;
        }
        if end.how != "held" {
            return Ok(end.code);
        }
        lease.change(|s, i| {
            s.vacate(i);
            let j = &mut s.jobs[i];
            j.attempt_queued = now();
            j.idle += 1;
            j.retry_after
                .insert(name.clone(), now() + 1000 * (1u64 << j.idle.min(6)));
            Ok(())
        })?;
    }
    Ok(worker::cancel_code())
}
struct Work<'a> {
    home: &'a Path,
    pool: &'a Pool,
    root: &'a Path,
    root_id: Option<String>,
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
            simulators: end.simulators,
            others: end.others,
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
    fn send(
        &self,
        host: Option<&str>,
        os: &str,
        req: &Request,
    ) -> Result<(Option<String>, u64, Option<End>)> {
        let key = &req.key;
        if self.task.quick {
            return host
                .map(|h| worker::prepare(self.home, h, &self.mirror, os))
                .transpose()
                .map(|bin| (bin, 0, None));
        }
        let (bin, dest) = if let Some(host) = host {
            let bin = worker::prepare(self.home, host, &self.mirror, os)?;
            if let Some(end) = handoff::available(host, &bin, req)? {
                return Ok((Some(bin), 0, Some(end)));
            }
            (Some(bin), format!("{host}:.cache/cfleet/incoming/{key}/"))
        } else {
            let dir = self.home.join("incoming").join(key);
            mkdir(&dir)?;
            mkdir(&self.home.join("inputs").join(&self.mirror))?;
            (None, dir.to_str().context("invalid path")?.to_owned())
        };
        let sent = files::sync(
            host,
            &format!("{}/", self.stage.display()),
            &dest,
            Some(&self.mirror),
        )?;
        Ok((bin, sent, None))
    }
    fn attempt(&self, lease: &Lease, j: &Job, log: &[Record]) -> Result<End> {
        let name = j.machine.as_ref().unwrap();
        let host = self.pool.machine[name].ssh.as_deref();
        let start = now();
        let key = format!("{}-{}", j.id, j.attempt);
        let machine = &self.pool.machine[name];
        let (free, rank) = lease.observe(|s, i| {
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
            prefix: if machine.mirrors.is_some() {
                format!("{}-", j.project)
            } else {
                self.prefix.clone()
            },
            folder: machine
                .mirrors
                .as_ref()
                .map(|m| format!("{m}/{}-{}", j.project, j.lane)),
            direct: None,
            here: false,
            seed: self.project.seed.clone(),
            keep: self.project.skip.clone(),
            demand: capacity::Demand::new(machine, j, name),
            policy: limits::Policy {
                project: j.project.clone(),
                nested: lease.nested(),
                worker_account: false,
                quick: t.quick,
                away: t.away,
                when_away: t.when_away,
                lid_ok: t.lid_ok,
                memory_gb: t.memory,
                normal: t.priority == "normal",
                limits: machine.limits.clone(),
                free,
                rank,
                gpu: j.gpu,
                wait_ms: now().saturating_sub(j.queued),
                playing: self.project.playing.clone(),
                old_locks: self.project.old_locks.clone(),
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
            held: if lease.nested() {
                env::var("CFLEET_HELD").unwrap_or_default()
            } else {
                String::new()
            },
            argv: vec![
                self.task
                    .command
                    .replace("{threads}", &j.threads.to_string()),
            ],
        };
        let uploaded = self.send(host, &machine.os, &req);
        let sent_bytes = uploaded.as_ref().map_or(0, |v| v.1);
        let sent = now();
        let mut ran = 0;
        let mut fetched = 0;
        let tail = tail::Tail::new(self.pool);
        let end = match uploaded {
            Err(e) => {
                fault(&format!("{name}: {e:#}"));
                if e.is::<worker::Offline>() {
                    End::new(75, "offline")
                } else {
                    End::new(253, "not sent")
                }
            }
            Ok((_, _, Some(end))) => end,
            Ok((bin, _, None)) => {
                if j.gpu
                    && !j.quick
                    && let Err(e) = files::assets(self.home, &self.project, machine, false)
                {
                    fault(&format!("{e}"))
                }
                let estimate = if lease.nested() {
                    None
                } else {
                    usual(log, j, name)
                };
                let mut handoff = handoff::Handoff::default();
                let mut beat = || pulse(lease, self.pool, estimate, &req, j, &mut handoff);
                if beat()?.stop || worker::cancelled() {
                    return self.stopped_before_start(j, lease, sent.saturating_sub(start));
                }
                // Before it starts: the results can be fetched then, also if
                // this process is killed while the machine finishes.
                let receipt = files::Receipt {
                    key,
                    project: j.project.clone(),
                    lane: j.lane.clone(),
                    machine: name.clone(),
                    started: start,
                    root: Some(self.root.to_owned()),
                    root_id: self.root_id.clone(),
                };
                let _claim = receipt.hold(self.home)?;
                if !j.quick {
                    eprintln!("cfleet: running on {name}");
                }
                let done = worker::remote(host.zip(bin.as_deref()), &req, tail.as_ref(), beat);
                ran = now().saturating_sub(sent);
                if let Err(e) = &done {
                    fault(&format!("{name}: {e:#}"))
                }
                let before = now();
                let mut result = None;
                for i in 0..3 {
                    match receipt.get(
                        self.home,
                        self.pool,
                        self.root,
                        receipt.root_id.as_deref(),
                        false,
                    ) {
                        Ok(end) => {
                            result = Some(end);
                            break;
                        }
                        Err(e) => {
                            if i == 2 {
                                fault(&format!("{e:#}"))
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
                    fault(&format!("{e}"))
                }
                fetched = now().saturating_sub(before);
                let fetched_none = result.is_none();
                let end = result.unwrap_or_else(|| {
                    let code = done.unwrap_or(255);
                    // A failure of the file channel says nothing about whether
                    // the command ran. Read the independent completion record.
                    let marker = receipt.outcome(self.home, machine).ok().flatten();
                    if let Some(marker) = marker {
                        return End {
                            code: if marker.code == 0 { 252 } else { marker.code },
                            how: "not fetched".into(),
                            ..marker
                        };
                    }
                    if code == 255 {
                        End::new(255, "lost")
                    } else {
                        End::new(if code == 0 { 252 } else { code }, "not fetched")
                    }
                });
                if end.how == "lost" {
                    // An unacknowledged attempt may be replayed. Never mix
                    // its output into the replacement via a later fetch.
                    receipt.abandon(self.home)?;
                } else if fetched_none && end.how == "not fetched" {
                    eprintln!("cfleet: retry with cfleet fetch {}", j.lane);
                }
                end
            }
        };
        // Nothing ran, and it goes on waiting: no attempt to account for.
        if matches!(end.how.as_str(), "held" | "offline") {
            return Ok(end);
        }
        lease.record(Record {
            job: j.clone(),
            ended: now(),
            peak_mb: end.peak_mb,
            cpu_ms: end.cpu_ms,
            simulators: end.simulators,
            others: end.others,
            paused_ms: end.paused_ms,
            reading: end.reading.clone(),
            how: end.how.clone(),
            code: end.code,
            run_ms: ran,
            sent_bytes,
            send_ms: sent.saturating_sub(start),
            fetch_ms: fetched,
        })?;
        if let Some(tail) = &tail {
            tail.keep(self.home, j, &end.how)
        }
        Ok(end)
    }
}
pub fn task(
    home: &Path,
    pool: &Pool,
    mut t: Task,
    mac: bool,
    plan: bool,
    as_json: bool,
) -> Result<i32> {
    worker::signals();
    for word in &t.words {
        t.command.push(' ');
        t.command.push_str(word);
    }
    let (root, mut project) = Project::load(t.root.as_deref())?;
    t.quick = quick(t.quick, &t.command);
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
        mut reasons,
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
        who: submitter(t.who.clone()),
        owner: t.owner,
        allowed: t.allowed.clone(),
        alone: t.alone,
        why: t.why.clone(),
        fingerprint: files::hash(&serde_json::to_vec(&(&t.command, &project.env))?),
        ..Job::new()
    };
    let live = edit(home, |s| Ok(s.jobs.clone()))?;
    let log = read_log(home)?;
    j.family = history::family(&t.command);
    j.kind = project.kind(&t.command);
    j.estimates = j
        .eligible
        .iter()
        .map(|n| (n.clone(), history::estimate(&log, &j, n)))
        .collect();
    speed::inform(&log, &live, pool, &mut j);
    j.recent = history::built(&log, &j, if mac { 1_800_000 } else { history::MEMORY });
    if let Some(last) = j.recent.clone().filter(|n| j.eligible.contains(n)) {
        if mac {
            j.eligible.sort_by_key(|n| *n != last);
            j.warm = Some(last).filter(|n| !pool.machine[n].leaves);
        } else if j.quick {
            // It sends no files. Anywhere else it finds an empty folder.
            for name in j.eligible.extract_if(.., |n| *n != last) {
                reasons.insert(name, format!("the lane's files are on {last}"));
            }
        }
    }
    if plan {
        let prediction = edit(home, |s| {
            s.authorize(&mut j)?;
            Ok(history::placement(s, pool, &j, &reasons))
        })?;
        output(prediction, as_json);
        return Ok(if j.eligible.is_empty() { 1 } else { 0 });
    }
    ensure!(!j.eligible.is_empty(), "no eligible machines: {reasons:?}");
    ensure!(
        !home.canonicalize()?.starts_with(&root),
        "CFLEET_HOME must be outside the project"
    );
    files::sweep_scratch(home);
    let tmp = files::Scratch::new(home)?;
    let stage = tmp.path().join("snapshot");
    let inputs = if t.quick {
        mkdir(&stage)?;
        Map::new()
    } else if let Some(path) = &t.from {
        files::snapshot(
            home,
            &path.canonicalize()?,
            &Project {
                skip: project.skip.clone(),
                allow_private: project.allow_private.clone(),
                ..Default::default()
            },
            &t.lane,
            &[],
            &stage,
            true,
        )?
    } else {
        files::snapshot(home, &root, &project, &t.lane, &t.also, &stage, true)?
    };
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
        root_id: files::identity(&root),
        root: &root,
        stage: &stage,
        task: &t,
        env: std::mem::take(&mut project.env),
        project,
        prefix,
        mirror,
    };
    let folder = match &pool.machine[&pool.local].mirrors {
        Some(m) => PathBuf::from(env::var_os("HOME").context("no HOME")?)
            .join(m)
            .join(format!("{}-{}", j.project, j.lane)),
        None => home.join("mirrors").join(&work.mirror),
    };
    if let Some(parent) = Lease::parent(home, pool, &mut j, &work.mirror, &folder)? {
        let end = work.attempt(&parent, &j, &log)?;
        return Ok(if worker::cancelled() {
            worker::cancel_code()
        } else {
            end.code
        });
    }
    let lease = Lease::join(home, j)?;
    let mut failed = 0;
    let mut offline_since = None;
    let mut offline = std::collections::BTreeSet::new();
    while let Some(job) = wait(&lease, pool)? {
        let end = work.attempt(&lease, &job, &log)?;
        if worker::cancelled() {
            return Ok(worker::cancel_code());
        }
        // Nobody here asked for it: the machine is shutting down, or somebody
        // ended the worker there. Either way the command didn't finish.
        let mut end = end;
        if end.how == "cancelled" {
            end.how = "disconnected".into();
        }
        if matches!(end.how.as_str(), "lost" | "disconnected") {
            let machine = job.machine.as_ref().unwrap();
            let rest = lease.change(|s, _| Ok(s.dropped(machine).zip(s.dropping(machine))))?;
            if let Some((until, times)) = rest {
                eprintln!(
                    "cfleet: {machine} dropped its connection {times} times within the hour. Others go first for {} minutes.",
                    until.saturating_sub(now()).div_ceil(60_000)
                );
            }
            if !pool.machine[machine].leaves {
                fault(&format!(
                    "connection to {machine} lost. Job will not be replayed."
                ));
                return Ok(255);
            }
            fault(&format!(
                "connection to {machine} lost. Retrying this restartable job."
            ));
        }
        if end.how == "lost" {
            // With no completion acknowledgement the old worker can still
            // be alive. Wait beyond its heartbeat timeout before re-admitting.
            let until = std::time::Instant::now() + Duration::from_secs(30);
            eprintln!("cfleet: worker disconnected; waiting for the previous lease to expire");
            while std::time::Instant::now() < until {
                if worker::cancelled() {
                    return Ok(worker::cancel_code());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        if end.how != "offline" {
            offline_since = None;
            offline.clear();
        }
        match end.how.as_str() {
            "offline" => {
                offline.insert(job.machine.clone().unwrap());
                let start = offline_since.get_or_insert_with(std::time::Instant::now);
                if offline.len() == job.eligible.len()
                    && start.elapsed().as_secs() >= pool.offline_wait_secs.unwrap_or(180)
                {
                    fault("no eligible worker answered");
                    return Ok(75);
                }
            }
            "not sent" => {
                failed += 1;
                if failed >= 3 {
                    return Ok(253);
                }
            }
            "stopped" | "held" | "lost" | "disconnected" => (),
            "graphics unavailable" if job.eligible.len() > 1 => (),
            _ => return Ok(end.code),
        }
        lease.change(|s, i| {
            let old = s.vacate(i).unwrap();
            if end.how == "offline" {
                // One that may leave is left alone longer: asking keeps it awake.
                let rest = if pool.machine[&old].leaves {
                    300_000
                } else {
                    30_000
                };
                s.rest(&old, now() + rest);
            }
            let rests = s.down.get(&old).copied().unwrap_or(0);
            let j = &mut s.jobs[i];
            if matches!(end.how.as_str(), "held" | "offline") {
                j.idle += 1;
            }
            if matches!(end.how.as_str(), "stopped" | "lost" | "disconnected") {
                j.grant = None;
                j.allowed = None;
            }
            if end.how == "held" || end.how == "graphics unavailable" {
                j.retry_after
                    .insert(old, now() + 1000 * (1u64 << j.idle.min(6)));
            } else if matches!(end.how.as_str(), "lost" | "disconnected") {
                // Without another machine to go to, it waits as long.
                j.retry_after.insert(old, rests.max(now() + 60_000));
            } else if end.how == "offline" {
                j.retry_after.insert(old, now() + 15_000);
            } else if end.how == "not sent" {
                j.retry_after.insert(old, now() + 1000);
            }
            j.attempt_queued = now();
            if let Some(n) = j.reserved.clone() {
                j.eligible.sort_by_key(|k| k != &n)
            }
            Ok(())
        })?;
    }
    Ok(worker::cancel_code())
}
