// One coordinator owns admission. The mutex is held only for state transitions.
// Per-client locks distinguish a dead submitter from one waiting on a busy host.
use crate::*;
use fs::File;
use std::io::{Read, Seek, SeekFrom};

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Hold {
    pub until: u64,
    pub deadline: Option<u64>,
    pub why: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Job {
    pub id: String,
    pub project: String,
    pub lane: String,
    pub label: String,
    pub who: Option<String>,
    pub eligible: Vec<String>,
    pub want: u32,
    pub gpu: bool,
    #[serde(default)]
    pub cuda: bool,
    #[serde(default)]
    pub quick: bool,
    pub alone: bool,
    pub owner: bool,
    pub here: bool,
    pub queued: u64,
    pub started: Option<u64>,
    pub machine: Option<String>,
    pub threads: u32,
    /// Turns it took. Names its folders on the machines, so it never goes back.
    pub attempt: u32,
    /// Turns in which nothing ran: the machine didn't answer, or held it.
    #[serde(default)]
    pub idle: u32,
    pub reserved: Option<String>,
    pub why: Option<String>,
    #[serde(default)]
    pub allowed: Option<String>,
    #[serde(default)]
    pub grant: Option<String>,
    #[serde(default)]
    pub warm: Option<String>,
    /// Where its lane was last built. Goes before an even load.
    #[serde(default)]
    pub recent: Option<String>,
    pub fingerprint: String,
    #[serde(default)]
    pub family: String,
    /// The kind of work, such as `cargo test`. Never more of the command.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub estimates: Map<String, history::Estimate>,
    #[serde(default)]
    pub attempt_queued: u64,
    #[serde(default)]
    pub input_bytes: u64,
    pub files: String,
    pub retry_after: Map<String, u64>,
    /// Runs inside this one, by their id: the lanes from the outermost to the
    /// run's own, which it has or waits for. It holds all the others.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub inner: Map<String, Vec<String>>,
}
impl Job {
    pub fn new() -> Self {
        let queued = now();
        Self {
            id: format!("{queued}-{}", std::process::id()),
            queued,
            ..Default::default()
        }
    }
    /// How often it really started.
    pub fn starts(&self) -> u32 {
        self.attempt.saturating_sub(self.idle)
    }
    /// The cores it likely keeps busy on a machine.
    pub fn cores(&self, name: &str) -> f64 {
        let usual = self.estimates.get(name).map_or(4., |e| e.cores);
        usual.min(self.want as f64)
    }
    /// The threads it has on a machine, or has reserved there.
    fn holds(&self, name: &str, m: &Machine) -> u32 {
        if self.reserved.as_deref() == Some(name) {
            self.want.min(m.most.unwrap_or(m.threads))
        } else if self.machine.as_deref() == Some(name) {
            self.threads
        } else {
            0
        }
    }
}
/// Who submits: what the caller said, or the session of a tool that sets its
/// own variable.
pub fn submitter(said: Option<String>) -> Option<String> {
    said.or_else(|| env::var("T3CODE_THREAD_ID").ok())
        .filter(|s| !s.is_empty())
}
#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub jobs: Vec<Job>,
    pub mine: Map<String, Hold>,
    pub free: Option<(String, u64)>,
    pub avoid: Map<String, Map<String, Hold>>,
    /// Machines that didn't answer, and until when others go first.
    #[serde(default)]
    pub down: Map<String, u64>,
    /// When machines lost a job's connection, over the last DROPS_KEPT.
    #[serde(default)]
    pub drops: Map<String, Vec<u64>>,
    /// Exclusive jobs that ran one after another on a machine.
    #[serde(default)]
    pub rows: Map<String, Row>,
}
// Emptying a machine is what an exclusive job costs the others. So the next
// one follows it directly, until such a row has lasted ROW.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Row {
    spent: u64,
    ended: u64,
}
// One lost connection can be chance. A machine that loses another within the
// hour is passed over, longer each time. Its jobs on one link go together.
const DROPS_KEPT: u64 = 3_600_000;
const SAME_DROP: u64 = 60_000;
const DROP_REST: u64 = 300_000;
const ROW: u64 = 300_000;
const ROW_GAP: u64 = 10_000;
#[derive(Serialize, Deserialize, Clone)]
pub struct Record {
    #[serde(flatten)]
    pub job: Job,
    pub ended: u64,
    pub how: String,
    pub code: i32,
    pub send_ms: u64,
    #[serde(default)]
    pub sent_bytes: u64,
    pub fetch_ms: u64,
    pub run_ms: u64,
    #[serde(default)]
    pub peak_mb: u64,
    #[serde(default)]
    pub paused_ms: u64,
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub simulators: Option<u32>,
    /// The cores that everything else on the machine kept busy meanwhile.
    #[serde(default)]
    pub others: Option<f64>,
    #[serde(default)]
    pub reading: Option<limits::Reading>,
}
pub fn read_log(dir: &Path) -> Result<Vec<Record>> {
    let p = dir.join("jobs.jsonl");
    if !p.try_exists()? {
        return Ok(vec![]);
    }
    // A power cut can leave any bytes in a line. The others still count.
    Ok(fs::read(p)?
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}
pub fn save(path: &Path, obj: &impl Serialize) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut tmp, obj)?;
    tmp.persist(path)?;
    Ok(())
}
fn live(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("live-{id}"))
}
pub fn edit<T>(dir: &Path, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let lock = File::options()
        .create(true)
        .append(true)
        .open(dir.join("mutex"))?;
    let start = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                ensure!(
                    !worker::cancelled() && start.elapsed() < Duration::from_secs(60),
                    "could not acquire queue lock"
                );
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let p = dir.join("state.json");
    let mut s: State = if p.try_exists()? {
        serde_json::from_reader(File::open(&p)?)?
    } else {
        State::default()
    };
    let before = serde_json::to_vec(&s)?;
    let at = now();
    s.mine.retain(|_, h| h.until > at);
    for job in &mut s.jobs {
        if job.grant.as_ref().is_some_and(|n| !s.mine.contains_key(n)) {
            job.grant = None
        }
    }
    s.avoid.retain(|_, map| {
        map.retain(|_, h| h.until > at);
        !map.is_empty()
    });
    if s.free.as_ref().is_some_and(|(_, end)| *end <= at) {
        s.free = None
    }
    s.down.retain(|_, until| *until > at);
    s.drops.retain(|_, times| {
        times.retain(|t| at.saturating_sub(*t) < DROPS_KEPT);
        !times.is_empty()
    });
    s.rows
        .retain(|_, row| at.saturating_sub(row.ended) < ROW_GAP);
    let mut dead = Vec::new();
    for id in s.jobs.iter().flat_map(|j| j.inner.keys().chain([&j.id])) {
        let path = live(dir, id);
        if !path.try_exists()? {
            dead.push(id.clone());
            continue;
        }
        let file = File::open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                dead.push(id.clone());
                fs::remove_file(path)?;
            }
            Err(fs::TryLockError::WouldBlock) => (),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    s.jobs.retain(|j| !dead.contains(&j.id));
    for j in &mut s.jobs {
        j.inner.retain(|id, _| !dead.contains(id));
    }
    let result = f(&mut s)?;
    if before != serde_json::to_vec(&s)? || !dead.is_empty() || !p.exists() {
        save(&p, &s)?
    }
    Ok(result)
}
fn listed(name: &str) -> Vec<String> {
    let text = env::var(name).unwrap_or_default();
    let parts = text.split(':').filter(|s| !s.is_empty());
    parts.map(str::to_owned).collect()
}
/// The folder locks of the jobs that this process runs in. None if they have
/// ended: a server that a job started keeps its environment.
pub fn held(dir: &Path) -> Vec<String> {
    let Ok(key) = env::var("CFLEET_PARENT") else {
        return vec![];
    };
    let state = fs::read(dir.join("state.json")).ok();
    let state = state.and_then(|b| serde_json::from_slice::<State>(&b).ok());
    let runs = |s: State| {
        let mut jobs = s.jobs.iter();
        jobs.any(|j| format!("{}-{}", j.id, j.attempt) == key)
    };
    if state.is_some_and(runs) {
        listed("CFLEET_HELD")
    } else {
        vec![]
    }
}
pub struct Lease<'a> {
    pub dir: &'a Path,
    pub id: String,
    permit: Option<File>,
    /// Of a nested run that uses a lane: its own id, and proof that it is alive.
    inner: Option<(String, File)>,
}
impl<'a> Lease<'a> {
    // A nested local run shares its parent's allocation. It can read
    // cancellation state and record a result but must never release it.
    /// `mirror` and `folder`: its lane here, by name and by place.
    pub fn parent(
        dir: &'a Path,
        pool: &Pool,
        job: &mut Job,
        mirror: &str,
        folder: &Path,
    ) -> Result<Option<Self>> {
        if !job.eligible.contains(&pool.local) || env::var("CFLEET_ACTIVE").as_deref() != Ok("1") {
            return Ok(None);
        }
        let Ok(key) = env::var("CFLEET_PARENT") else {
            return Ok(None);
        };
        // Locks, as two names can be one folder, and a quick run holds none.
        mkdir(folder.parent().context("no folder for lanes")?)?;
        let lock = files::folder_lock(dir, folder)?;
        let mut lanes = listed("CFLEET_HELD");
        ensure!(
            job.quick
                || !lanes.contains(&lock) && !listed("CFLEET_MIRRORS").iter().any(|m| m == mirror),
            "nested run cannot reuse an active lane"
        );
        lanes.push(lock);
        let inner = if job.quick {
            None // It uses the lane as it is, and waits for nobody.
        } else {
            let file = File::create_new(live(dir, &job.id))?;
            file.lock()?;
            Some((job.id.clone(), file))
        };
        let joined = edit(dir, |state| {
            ensure!(
                inner.is_none() || !state.waits_for_itself(&lanes),
                "lane {} is in use by a job that waits for this one. Both would wait forever",
                job.lane
            );
            let parent = state
                .jobs
                .iter_mut()
                .find(|p| {
                    p.machine.as_ref() == Some(&pool.local)
                        && format!("{}-{}", p.id, p.attempt) == key
                })
                .context("parent allocation expired")?;
            ensure!(
                !job.gpu || parent.gpu,
                "nested GPU work needs a GPU allocation"
            );
            ensure!(
                !job.alone || parent.alone,
                "exclusive work needs an exclusive parent"
            );
            job.threads = job.want.min(parent.threads);
            job.machine = parent.machine.clone();
            job.attempt = 1;
            job.started = Some(now());
            if inner.is_some() {
                parent.inner.insert(job.id.clone(), lanes);
            }
            Ok(parent.id.clone())
        });
        if joined.is_err() && inner.is_some() {
            let _ = fs::remove_file(live(dir, &job.id));
        }
        Ok(Some(Self {
            dir,
            id: joined?,
            permit: None,
            inner,
        }))
    }
    pub fn nested(&self) -> bool {
        self.permit.is_none()
    }
    pub fn join(dir: &'a Path, job: Job) -> Result<Self> {
        ensure!(job.want > 0, "threads must be positive");
        let file = File::create_new(live(dir, &job.id))?;
        file.lock()?;
        let id = job.id.clone();
        let estimates = if job.estimates.is_empty() {
            read_log(dir).map(|log| {
                let of = |n: &String| (n.clone(), history::estimate(&log, &job, n));
                job.eligible.iter().map(of).collect()
            })
        } else {
            Ok(job.estimates.clone())
        };
        let joined = edit(dir, |s| {
            let mut job = job;
            job.estimates = estimates?;
            ensure!(
                !job.inner.values().any(|lanes| s.waits_for_itself(lanes)),
                "the folder is in use by a job that waits for this one. Both would wait forever"
            );
            s.authorize(&mut job)?;
            s.jobs.push(job);
            Ok(())
        });
        if let Err(e) = joined {
            let _ = fs::remove_file(live(dir, &id));
            return Err(e);
        }
        Ok(Self {
            dir,
            id,
            permit: Some(file),
            inner: None,
        })
    }
    /// A place, if there is one now. A machine that was disabled or removed
    /// since this job came gets no more of them.
    pub fn admit(&self, pool: &Pool) -> Result<Option<Job>> {
        self.change(|s, i| {
            // In here, or the answer could be old by the time of the turn.
            for name in pool.gone(self.dir) {
                if s.jobs[i].eligible.contains(&name) {
                    s.jobs[i].retry_after.insert(name, now() + 5000);
                }
            }
            Ok(s.admit(pool, i))
        })
    }
    // save() publishes complete snapshots by atomic rename. A read-only
    // heartbeat must never queue behind a writer or prolong a deadline.
    pub fn observe<T>(&self, f: impl FnOnce(&State, usize) -> Result<T>) -> Result<T> {
        let mut state: State = serde_json::from_reader(File::open(self.dir.join("state.json"))?)?;
        let at = now();
        state.mine.retain(|_, h| h.until > at);
        if state.free.as_ref().is_some_and(|(_, t)| *t <= at) {
            state.free = None
        }
        let i = state
            .jobs
            .iter()
            .position(|j| j.id == self.id)
            .context("queue entry disappeared")?;
        f(&state, i)
    }
    pub fn change<T>(&self, f: impl FnOnce(&mut State, usize) -> Result<T>) -> Result<T> {
        edit(self.dir, |s| {
            let i = s
                .jobs
                .iter()
                .position(|j| j.id == self.id)
                .context("queue entry disappeared")?;
            f(s, i)
        })
    }
    pub fn record(&self, mut r: Record) -> Result<()> {
        r.job.attempt = r.job.starts();
        r.job.idle = 0;
        r.job.inner.clear();
        // Logging must not wait on a busy admission mutex. Never leave a
        // partial record visible when compacting an oversized ledger.
        let writer = File::options()
            .create(true)
            .append(true)
            .open(self.dir.join("ledger.lock"))?;
        writer.lock()?;
        let path = self.dir.join("jobs.jsonl");
        let mut line = serde_json::to_vec(&r)?;
        line.push(b'\n');
        let mut out = File::options()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        // A writer that was cut off leaves half a line. It costs only itself.
        let mut last = *b"\n";
        if out.metadata()?.len() > 0 {
            out.seek(SeekFrom::End(-1))?;
            out.read_exact(&mut last)?;
        }
        if last != *b"\n" {
            line.insert(0, b'\n')
        }
        out.write_all(&line)?;
        // Or a power cut takes the last minute's records.
        out.sync_data()?;
        if out.metadata()?.len() > 32 * 1024 * 1024 {
            let bytes = fs::read(&path)?;
            let tail = &bytes[bytes.len() / 2..];
            if let Some(n) = tail.iter().position(|b| *b == b'\n') {
                let mut tmp = tempfile::NamedTempFile::new_in(self.dir)?;
                tmp.write_all(&tail[n + 1..])?;
                tmp.as_file().sync_data()?;
                tmp.persist(path)?;
                File::open(self.dir)?.sync_all()?;
            }
        }
        Ok(())
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if self.nested() {
            if let Some((id, _)) = &self.inner {
                let _ = self.change(|s, i| {
                    s.jobs[i].inner.remove(id);
                    Ok(())
                });
                let _ = fs::remove_file(live(self.dir, id));
            }
            return;
        }
        let _ = edit(self.dir, |s| {
            if let Some(i) = s.jobs.iter().position(|j| j.id == self.id) {
                s.vacate(i);
            }
            s.jobs.retain(|j| j.id != self.id);
            Ok(())
        });
        let _ = fs::remove_file(live(self.dir, &self.id));
    }
}
impl State {
    /// Whether the last of these lanes is free only after the others are. A lane
    /// that a run was started in is held until that run ends.
    fn waits_for_itself(&self, lanes: &[String]) -> bool {
        let (wanted, held) = lanes.split_last().unwrap();
        let mut next = vec![wanted];
        let mut seen = vec![];
        while let Some(lane) = next.pop() {
            if held.contains(lane) {
                return true;
            }
            if seen.contains(&lane) {
                continue;
            }
            seen.push(lane);
            for chain in self.jobs.iter().flat_map(|j| j.inner.values()) {
                next.extend(chain.windows(2).filter(|w| &w[0] == lane).map(|w| &w[1]));
            }
        }
        false
    }
    pub fn authorize(&self, job: &mut Job) -> Result<()> {
        let Some(reason) = &job.allowed else {
            return Ok(());
        };
        ensure!(
            !reason.trim().is_empty(),
            "--allowed needs the owner's words"
        );
        let mut held = job
            .eligible
            .iter()
            .filter(|name| self.mine.contains_key(*name));
        let Some(name) = held.next() else {
            eprintln!("cfleet: --allowed changes nothing. No eligible machine is reserved.");
            job.allowed = None;
            return Ok(());
        };
        ensure!(
            held.next().is_none(),
            "multiple reserved machines. Use --on to select one"
        );
        job.grant = Some(name.clone());
        eprintln!("cfleet: the owner allows this job on {name}");
        Ok(())
    }
    /// Others go first until then, or longer if that was said before.
    pub fn rest(&mut self, name: &str, until: u64) {
        let old = self.down.entry(name.into()).or_default();
        *old = until.max(*old);
    }
    /// A job lost its connection there. Until when others go first, if this
    /// keeps happening.
    pub fn dropped(&mut self, name: &str) -> Option<u64> {
        let at = now();
        let times = self.drops.entry(name.into()).or_default();
        if times
            .last()
            .is_none_or(|t| at.saturating_sub(*t) >= SAME_DROP)
        {
            times.push(at);
        }
        let again = times.len() as u64 - 1;
        if again == 0 {
            return None;
        }
        self.rest(name, at + DROP_REST * again.min(3));
        self.down.get(name).copied()
    }
    /// How often its connection dropped within the hour, while it is passed
    /// over for that.
    pub fn dropping(&self, name: &str) -> Option<usize> {
        let rests = self.down.get(name).is_some_and(|until| *until > now());
        let times = self.drops.get(name).map_or(0, Vec::len);
        (rests && times > 1).then_some(times)
    }
    /// The job leaves its machine. Which one that was.
    pub fn vacate(&mut self, i: usize) -> Option<String> {
        let job = &mut self.jobs[i];
        let name = job.machine.take()?;
        let started = job.started.take();
        if job.alone
            && !job.quick
            && let Some(started) = started
        {
            let row = self.rows.entry(name.clone()).or_default();
            row.ended = now();
            row.spent += row.ended.saturating_sub(started);
        }
        Some(name)
    }
    /// The exclusive job that follows directly on the one that just ended here.
    fn next_in_row(&self, name: &str) -> Option<&Job> {
        let row = self.rows.get(name)?;
        if row.spent >= ROW || now().saturating_sub(row.ended) >= ROW_GAP {
            return None;
        }
        let waits = |o: &&Job| {
            o.machine.is_none()
                && !o.quick
                && !self.blocked(o, name)
                && self.preferred(o).iter().any(|n| n == name)
        };
        if self.jobs.iter().filter(waits).any(|o| o.owner) {
            return None;
        }
        self.jobs
            .iter()
            .filter(waits)
            .filter(|o| o.alone)
            .min_by_key(|o| (o.queued, &o.id))
    }
    pub fn blocked(&self, job: &Job, name: &str) -> bool {
        !job.quick && self.mine.contains_key(name) && job.grant.as_deref() != Some(name)
    }
    pub fn preferred(&self, j: &Job) -> Vec<String> {
        let at = now();
        let mut names: Vec<_> = j
            .eligible
            .iter()
            .filter(|&n| j.retry_after.get(n).is_none_or(|t| *t <= at))
            .cloned()
            .collect();
        let avoided = |n: &String| {
            j.grant.as_ref() != Some(n)
                && self
                    .avoid
                    .get(&j.project)
                    .is_some_and(|m| m.contains_key(n))
        };
        if names.iter().any(|n| !avoided(n) && !self.blocked(j, n)) {
            names.retain(|n| !avoided(n))
        }
        let down = |n: &String| self.down.get(n).is_some_and(|until| *until > at);
        if names.iter().any(|n| !down(n) && !self.blocked(j, n)) {
            names.retain(|n| !down(n))
        }
        names.sort_by_key(|n| !self.free.as_ref().is_some_and(|(k, _)| k == n));
        names.sort_by_key(|n| j.grant.as_ref() != Some(n));
        if let Some(first) = names.first()
            && j.warm.as_ref() == Some(first)
            && j.attempt == 0
            && at.saturating_sub(j.queued) < 90_000
            && !self.blocked(j, first)
            && self
                .jobs
                .iter()
                .filter(|o| {
                    o.machine.is_none() && o.queued < j.queued && o.eligible.contains(first)
                })
                .take(2)
                .count()
                < 2
        {
            names.truncate(1);
        }
        names
    }
    pub fn room(&self, pool: &Pool, name: &str, j: &Job) -> Option<u32> {
        if self.blocked(j, name) {
            return None;
        }
        let m = pool.machine.get(name)?;
        let mut used = 0u32;
        if j.quick {
            let active = self
                .jobs
                .iter()
                .filter(|o| o.machine.as_deref() == Some(name));
            if active.clone().any(|o| o.alone) || active.clone().filter(|o| o.quick).count() >= 2 {
                return None;
            }
            // Where only quick ones are left, an exclusive job has its turn next.
            let emptied = active.clone().all(|o| o.quick)
                && self.jobs.iter().any(|o| {
                    o.alone
                        && !o.quick
                        && o.machine.is_none()
                        && o.queued < j.queued
                        && !self.blocked(o, name)
                        && self.preferred(o).iter().any(|n| n == name)
                });
            return (!emptied).then_some(1);
        }
        let here = |o: &Job| o.quick && o.machine.as_deref() == Some(name);
        if j.alone && self.jobs.iter().any(here) {
            return None; // For 20 seconds at most
        }
        let active: Vec<_> = self
            .jobs
            .iter()
            .filter(|o| {
                o.id != j.id
                    && !o.quick
                    && (o.machine.as_deref() == Some(name) || o.reserved.as_deref() == Some(name))
            })
            .collect();
        let collision =
            |a: &Job, b: &Job| !a.here && !b.here && a.project == b.project && a.lane == b.lane;
        if active
            .iter()
            .any(|o| o.alone || j.alone || (j.cuda && o.gpu || j.gpu && o.cuda) || collision(j, o))
        {
            return None;
        }
        let gpu = active.iter().filter(|o| o.gpu).count() as u32;
        if j.gpu && gpu >= m.gpu_slots {
            return None;
        }
        let mut cores = 0.;
        let cost = |o: &Job| o.cores(name);
        let time = now();
        for o in &active {
            used = used.saturating_add(o.holds(name, m));
            cores += cost(o);
        }
        let left = m.threads.saturating_sub(used);
        let want = j.want.min(m.most.unwrap_or(m.threads)).min(m.threads);
        let fits = |o: &Job| {
            active.len() < m.slots as usize
                && left
                    >= o.want
                        .min(m.most.unwrap_or(m.threads))
                        .min(m.threads)
                        .div_ceil(2)
                || m.limits.cores.is_some_and(|budget| {
                    cores + cost(o) <= budget
                        && active.len() < m.limits.max_jobs.unwrap_or(m.slots) as usize
                })
        };
        if !fits(j) {
            return None;
        }
        let next = self.next_in_row(name);
        if next.is_some_and(|o| o.id != j.id) {
            return None;
        }
        if next.is_none() && j.reserved.as_deref() != Some(name) {
            for ahead in self.jobs.iter().filter(|o| {
                o.machine.is_none()
                    && !o.quick
                    && o.id != j.id
                    && !self.blocked(o, name)
                    && (!o.owner, o.queued, &o.id) < (!j.owner, j.queued, &j.id)
                    && self.preferred(o).iter().any(|n| n == name)
            }) {
                if active.iter().any(|o| collision(ahead, o)) {
                    continue;
                }
                if ahead.alone {
                    let left = active
                        .iter()
                        .filter_map(|o| {
                            Some(
                                o.estimates
                                    .get(name)?
                                    .usual_ms?
                                    .saturating_sub(time.saturating_sub(o.started?)),
                            )
                        })
                        .max()
                        .unwrap_or(0);
                    if !ahead.owner
                        && !active.is_empty()
                        && j.estimates
                            .get(name)
                            .and_then(|e| e.usual_ms)
                            .is_some_and(|duration| {
                                duration <= left
                                    || duration <= 60_000
                                        && time.saturating_sub(ahead.queued) < 120_000
                            })
                    {
                        continue;
                    }
                    return None;
                }
                if ahead.gpu
                    && (gpu >= m.gpu_slots
                        || ahead.cuda && gpu > 0
                        || active.iter().any(|o| o.cuda))
                {
                    // An exclusive GPU waiter must not block unrelated CPU
                    // work or be starved by a stream of newer GPU jobs.
                    if ahead.cuda && j.gpu {
                        return None;
                    }
                    continue;
                }
                if fits(ahead)
                    || m.limits.cores.is_none()
                    || time.saturating_sub(ahead.queued) > 300_000
                {
                    return None;
                }
            }
        }
        Some(if left >= want.div_ceil(2) {
            left.min(want)
        } else {
            want
        })
    }
    /// The share of its threads that other jobs have.
    fn load(&self, name: &str, m: &Machine, j: &Job) -> f64 {
        let others = self.jobs.iter().filter(|o| o.id != j.id && !o.quick);
        let used: u32 = others.map(|o| o.holds(name, m)).sum();
        f64::from(used) / f64::from(m.threads.max(1))
    }
    /// The machine with room where the job is expected to end first, if that
    /// one is clearly ahead. Otherwise the usual one.
    pub fn choose(&self, pool: &Pool, j: &Job) -> Option<(String, u32)> {
        let mut open: Vec<_> = self
            .preferred(j)
            .into_iter()
            .filter(|n| Some(n) != j.machine.as_ref())
            .filter_map(|name| self.room(pool, &name, j).map(|threads| (name, threads)))
            .collect();
        let first = Some(&open.first()?.0);
        let free = self.free.as_ref().map(|(n, _)| n);
        if [j.reserved.as_ref(), j.grant.as_ref(), free].contains(&first) {
            return Some(open.swap_remove(0));
        }
        let usual = self.usual_place(pool, j, &open);
        let ms = |i: usize| {
            let (name, _) = &open[i];
            let expect = j.estimates.get(name)?.expect.as_ref()?;
            Some(expect.ms(self.busy(name, j)))
        };
        let best = ms(usual).and_then(|now| {
            (0..open.len())
                .filter_map(|i| Some((i, ms(i)?)))
                .filter(|(_, then)| now >= then * speed::CLEAR && now - then > speed::WORTH_MS)
                .min_by(|a, b| a.1.total_cmp(&b.1))
        });
        let best = best.map_or(usual, |(i, _)| i);
        Some(open.swap_remove(best))
    }
    /// The first. Of those with the same order, the one that built the lane
    /// last, or else the one with the least to do, or that such work is yet to
    /// be tried on.
    fn usual_place(&self, pool: &Pool, j: &Job, open: &[(String, u32)]) -> usize {
        let order = |i: usize| pool.machine[&open[i].0].order;
        let even = || (0..open.len()).filter(|i| order(*i) == order(0));
        let tried = |i: usize| j.estimates.get(&open[i].0).map_or(0, |e| e.tried);
        let load = |i: usize| self.load(&open[i].0, &pool.machine[&open[i].0], j);
        even()
            .find(|i| Some(&open[*i].0) == j.recent.as_ref())
            .or_else(|| {
                even().min_by(|a, b| {
                    load(*a)
                        .total_cmp(&load(*b))
                        .then_with(|| tried(*a).cmp(&tried(*b)))
                })
            })
            .unwrap_or(0)
    }
    /// The cores that other jobs keep busy there.
    pub fn busy(&self, name: &str, j: &Job) -> f64 {
        let others = self.jobs.iter().filter(|o| o.id != j.id && !o.quick);
        others
            .filter(|o| o.machine.as_deref() == Some(name) || o.reserved.as_deref() == Some(name))
            .map(|o| o.cores(name))
            .sum()
    }
    pub fn admit(&mut self, pool: &Pool, i: usize) -> Option<Job> {
        let mut job = self.jobs[i].clone();
        let placement = self.choose(pool, &job);
        // Hold the replacement reservation until this transition, including
        // while the previous worker is terminating and returning its results.
        self.jobs[i].reserved = None;
        let (name, n) = placement?;
        job.machine = Some(name);
        job.reserved = None;
        job.threads = n;
        job.started = Some(now());
        job.attempt += 1;
        if !job.alone && !job.quick {
            self.rows.remove(job.machine.as_ref().unwrap());
        }
        self.jobs[i] = job.clone();
        Some(job)
    }
}
pub fn usual(log: &[Record], j: &Job, name: &str) -> Option<u64> {
    history::estimate(log, j, name).usual_ms
}
fn expiry(hours: f64) -> Result<u64> {
    ensure!(
        hours.is_finite() && hours > 0. && hours <= 8760.,
        "hours must be positive and at most one year"
    );
    Ok(now() + (hours * 3600000.).ceil() as u64)
}
fn outlook(j: &Job, log: &[Record], deadline: Option<u64>) -> Value {
    let ran = now().saturating_sub(j.started.unwrap_or_else(now));
    let estimate = j.machine.as_ref().and_then(|m| usual(log, j, m));
    let then = if j.machine.is_none() {
        "waiting"
    } else if deadline.is_none() {
        "finish"
    } else if j.here {
        "stop at deadline; run again manually"
    } else if j.eligible.len() == 1 {
        "restart after release"
    } else if estimate.is_some_and(|t| t > ran && now() + t - ran > deadline.unwrap()) {
        "seek another slot now"
    } else {
        "finish or restart at deadline"
    };
    json!({"id":j.id,"project":j.project,"lane":j.lane,"who":j.who,"machine":j.machine,"ran_ms":ran,"usual_ms":estimate,"then":then})
}
/// What `cfleet ledger` shows.
fn ledger(home: &Path, pool: &Pool, action: Action, as_json: bool) -> Result<Value> {
    let Action::Ledger {
        hours,
        jobs,
        ends,
        reasons,
        files,
        repeats,
        machine,
    } = action
    else {
        unreachable!()
    };
    ensure!(hours.is_finite() && hours > 0., "invalid hours");
    if let Some(n) = &machine {
        pool.check(n)?
    }
    let rows: Vec<_> = read_log(home)?
        .into_iter()
        .filter(|r| {
            now().saturating_sub(r.ended) < (hours * 3600000.) as u64
                && machine
                    .as_ref()
                    .is_none_or(|n| r.job.machine.as_ref() == Some(n))
        })
        .collect();
    let mut counts = Map::new();
    let mut repeated = Map::new();
    for r in &rows {
        *counts.entry(&r.how).or_insert(0) += 1;
        *repeated
            .entry(format!(
                "{}:{}:{}",
                r.job.project, r.job.fingerprint, r.job.files
            ))
            .or_insert(0) += 1;
    }
    repeated.retain(|_, v| *v > 1);
    let mut data = json!({"attempts":rows.len(),"run_ms":rows.iter().map(|r|r.run_ms).sum::<u64>(),"wait_ms":rows.iter().map(|r|r.job.started.unwrap_or(r.ended).saturating_sub(r.job.attempt_queued.max(r.job.queued))).sum::<u64>()});
    let totals = report::aggregate(&rows);
    data["by_project"] = totals["by_project"].clone();
    if ends {
        data["outcomes"] = totals["outcomes"].clone()
    }
    if repeats {
        data["again"] = totals["again"].clone()
    }
    if jobs || !as_json {
        data["jobs"] = json!(rows)
    }
    if ends {
        data["ends"] = json!(counts)
    }
    if reasons {
        data["reasons"] = json!(
            rows.iter()
                .flat_map(|r| r.job.why.iter().chain(r.job.allowed.iter()))
                .collect::<Vec<_>>()
        )
    }
    if files {
        data["files"] = json!({"sent_bytes":rows.iter().map(|r|r.sent_bytes).sum::<u64>(),"input_bytes":rows.iter().map(|r|r.job.input_bytes).sum::<u64>(),"send_ms":rows.iter().map(|r|r.send_ms).sum::<u64>(),"fetch_ms":rows.iter().map(|r|r.fetch_ms).sum::<u64>()})
    }
    if repeats {
        data["repeats"] = json!(repeated)
    }
    Ok(data)
}
pub fn control(home: &Path, pool: &Pool, action: Action, as_json: bool) -> Result<()> {
    // Everyone waits for `edit`, so nothing reads the ledger in there.
    if matches!(action, Action::Ledger { .. }) {
        output(ledger(home, pool, action, as_json)?, as_json);
        return Ok(());
    }
    let mut affected = vec![];
    let probe = matches!(&action, Action::Status { probe: true, .. });
    let mut data = edit(home, |s| {
        Ok(match action {
            Action::Status {
                machine, threads, ..
            } => {
                if let Some(m) = &machine {
                    pool.check(m)?
                }
                let machines:Vec<_>=pool.machine.iter()
                    .filter(|(n,_)|machine.as_ref().is_none_or(|k|k==*n))
                    .map(|(n,m)|{
                        let running:Vec<_>=s.jobs.iter().filter(|j|j.machine.as_ref()==Some(n)).collect();
                        let waiting=s.jobs.iter().filter(|j|j.machine.is_none()&&s.preferred(j).contains(n)).count();
                        json!({
                            "name":n,"os":m.os,"queued":s.jobs.iter().filter(|j|j.machine.is_none()&&s.preferred(j).first()==Some(n)).count(),
                            "longest_wait":s.jobs.iter().filter(|j|j.machine.is_none()&&s.preferred(j).first()==Some(n)).map(|j|now().saturating_sub(j.queued)/1000).max().unwrap_or(0),
                            "enabled":m.enabled, "running":running.len(), "waiting":waiting,
                            "threads":running.iter().map(|j|j.threads).sum::<u32>(),
                            "capacity":m.threads,"mine":s.mine.get(n),
                            "preferred":s.free.as_ref().is_some_and(|(k,_)|k==n)
                        })
                    }).collect();
                let jobs = s
                    .jobs
                    .iter()
                    .filter(|j| machine.as_ref().is_none_or(|m| j.eligible.contains(m)))
                    .map(|j| {
                        let mut j = j.clone();
                        if !threads && !as_json {
                            j.who = None
                        }
                        j
                    })
                    .collect::<Vec<_>>();
                let jobs: Vec<_> = jobs
                    .into_iter()
                    .map(|j| {
                        let mut data = json!(&j);
                        data["attempt"] = json!(j.starts());
                        if let Some(n) = &j.machine {
                            data["usual_ms"] = json!(j.estimates.get(n).and_then(|e| e.usual_ms));
                            data["elapsed_ms"] =
                                json!(now().saturating_sub(j.started.unwrap_or_else(now)));
                        } else {
                            data["wait_ms"] = json!(
                                s.preferred(&j)
                                    .iter()
                                    .filter(|k| pool.machine.contains_key(*k))
                                    .map(|n| history::forecast(s, pool, &j, n))
                                    .min()
                            );
                        }
                        data
                    })
                    .collect();
                json!({"at":now()/1000,"machines":machines,"jobs":jobs})
            }
            Action::Mine(m) => {
                if let Some(n) = &m.machine {
                    pool.check(n)?;
                    // Permission is attached to this reservation, never to
                    // a later reservation of the same machine.
                    for j in &mut s.jobs {
                        if j.grant.as_ref() == Some(n) {
                            j.grant = None
                        }
                    }
                    if m.off {
                        s.mine.remove(n);
                    } else {
                        ensure!(m.hours <= 168., "reservation cannot exceed one week");
                        let until = expiry(m.hours)? + m.delay.unwrap_or(0);
                        let deadline = if m.now {
                            Some(now())
                        } else {
                            m.delay.map(|ms| now() + ms)
                        };
                        ensure!(
                            deadline.is_none_or(|t| t < until),
                            "deadline must precede release"
                        );
                        if s.free.as_ref().is_some_and(|(k, _)| k == n) {
                            s.free = None
                        }
                        s.mine.insert(
                            n.clone(),
                            Hold {
                                until,
                                deadline,
                                why: None,
                            },
                        );
                    }
                } else {
                    ensure!(!m.now && !m.off && m.delay.is_none(), "name a machine")
                }
                affected = s
                    .jobs
                    .iter()
                    .filter(|j| {
                        m.machine.as_ref().is_none_or(|n| {
                            j.machine.as_ref() == Some(n)
                                || (j.machine.is_none() && j.eligible.contains(n))
                        })
                    })
                    .map(|j| {
                        let deadline = j.machine.as_ref().and_then(|n| s.mine.get(n)?.deadline);
                        (j.clone(), deadline)
                    })
                    .collect();
                json!({"mine":s.mine,"jobs":[]})
            }
            Action::Free { machine, hours } => {
                if let Some(n) = machine {
                    if n == "auto" {
                        s.free = None
                    } else {
                        pool.check(&n)?;
                        ensure!(
                            !s.mine.contains_key(&n),
                            "owner has reserved {n}; release it first"
                        );
                        s.free = Some((n, expiry(hours)?))
                    }
                }
                json!({"free":s.free.as_ref().map(|(n,t)|json!({"machine":n,"until":t/1000}))})
            }
            Action::Avoid {
                machine,
                hours,
                why,
                off,
            } => {
                let (_, p) = Project::load(None)?;
                let map = s.avoid.entry(p.name.clone()).or_default();
                if let Some(n) = machine {
                    pool.check(&n)?;
                    if off {
                        map.remove(&n);
                    } else {
                        map.insert(
                            n,
                            Hold {
                                until: expiry(hours)?,
                                deadline: None,
                                why,
                            },
                        );
                    }
                } else {
                    ensure!(!off, "name a machine")
                }
                json!({"project":p.name,"avoid":map})
            }
            _ => unreachable!(),
        })
    })?;
    if !affected.is_empty() {
        // The reservation holds already, whatever the ledger is like.
        let log = read_log(home).unwrap_or_else(|e| {
            fault(&format!("no estimates: {e:#}"));
            vec![]
        });
        let jobs = affected.iter().map(|(j, until)| outlook(j, &log, *until));
        data["jobs"] = jobs.collect();
    }
    if probe && let Some(rows) = data["machines"].as_array_mut() {
        limits::probe(home, pool, rows);
    }
    output(data, as_json);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pool(order: i32) -> Pool {
        let machine = |name: &str, order: i32| {
            format!("[machine.{name}]\nos='linux'\nthreads=100\nslots=10\norder={order}\n")
        };
        toml::from_str(&format!(
            "local='one'\n{}{}",
            machine("one", 1),
            machine("two", order)
        ))
        .unwrap()
    }
    fn job(id: &str, on: Option<&str>) -> Job {
        Job {
            id: id.into(),
            lane: id.into(),
            eligible: vec!["one".into(), "two".into()],
            want: 10,
            threads: 10,
            machine: on.map(Into::into),
            started: on.map(|_| now()),
            queued: now(),
            ..Default::default()
        }
    }
    #[test]
    fn machines_of_one_order_share_the_work() {
        let goes = |s: &State, p: &Pool, j: &Job| s.choose(p, j).unwrap().0;
        let (even, ranked) = (pool(1), pool(2));
        let mut s = State::default();
        let mut next = job("next", None);
        assert_eq!(goes(&s, &even, &next), "one");
        s.jobs.push(job("a", Some("one")));
        assert_eq!(goes(&s, &even, &next), "two");
        assert_eq!(goes(&s, &ranked, &next), "one");
        // What is reserved counts like what runs.
        let mut moving = job("b", Some("old"));
        moving.reserved = Some("two".into());
        s.jobs.push(moving);
        assert_eq!(goes(&s, &even, &next), "one");
        s.jobs.push(job("c", Some("one")));
        assert_eq!(goes(&s, &even, &next), "two");
        // The lane's last machine and the owner's word go before that.
        next.recent = Some("one".into());
        assert_eq!(goes(&s, &even, &next), "one");
        next.recent = None;
        s.free = Some(("one".into(), now() + 60_000));
        assert_eq!(goes(&s, &even, &next), "one");
    }
}
