// One coordinator owns admission. The mutex is held only for state transitions.
// Per-client locks distinguish a dead submitter from one waiting on a busy host.
use crate::*;
use fs::File;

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
    pub alone: bool,
    pub owner: bool,
    pub here: bool,
    pub queued: u64,
    pub started: Option<u64>,
    pub machine: Option<String>,
    pub threads: u32,
    pub attempt: u32,
    pub reserved: Option<String>,
    pub why: Option<String>,
    pub fingerprint: String,
    pub files: String,
    pub retry_after: Map<String, u64>,
}
impl Job {
    pub fn new() -> Self {
        let queued = now();
        Self {
            id: format!("{queued}-{}", std::process::id()),
            who: env::var("T3CODE_THREAD_ID").ok(),
            queued,
            ..Default::default()
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub jobs: Vec<Job>,
    pub mine: Map<String, Hold>,
    pub free: Option<(String, u64)>,
    pub avoid: Map<String, Map<String, Hold>>,
}
#[derive(Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub job: Job,
    pub ended: u64,
    pub how: String,
    pub code: i32,
    pub send_ms: u64,
    pub fetch_ms: u64,
    pub run_ms: u64,
}
pub fn read_log(dir: &Path) -> Result<Vec<Record>> {
    let p = dir.join("jobs.jsonl");
    if !p.try_exists()? {
        return Ok(vec![]);
    }
    fs::read_to_string(p)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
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
    lock.lock()?;
    let p = dir.join("state.json");
    let mut s: State = if p.try_exists()? {
        serde_json::from_reader(File::open(&p)?)?
    } else {
        State::default()
    };
    let before = serde_json::to_vec(&s)?;
    let at = now();
    s.mine.retain(|_, h| h.until > at);
    s.avoid.retain(|_, map| {
        map.retain(|_, h| h.until > at);
        !map.is_empty()
    });
    if s.free.as_ref().is_some_and(|(_, end)| *end <= at) {
        s.free = None
    }
    let mut dead = Vec::new();
    for j in &s.jobs {
        let path = live(dir, &j.id);
        if !path.try_exists()? {
            dead.push(j.id.clone());
            continue;
        }
        let file = File::open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                dead.push(j.id.clone());
                fs::remove_file(path)?;
            }
            Err(fs::TryLockError::WouldBlock) => (),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    s.jobs.retain(|j| !dead.contains(&j.id));
    let result = f(&mut s)?;
    if before != serde_json::to_vec(&s)? || !dead.is_empty() || !p.exists() {
        save(&p, &s)?
    }
    Ok(result)
}
pub struct Lease<'a> {
    pub dir: &'a Path,
    pub id: String,
    _file: File,
}
impl<'a> Lease<'a> {
    pub fn join(dir: &'a Path, job: Job) -> Result<Self> {
        ensure!(job.want > 0, "threads must be positive");
        let file = File::create_new(live(dir, &job.id))?;
        file.lock()?;
        let lease = Self {
            dir,
            id: job.id.clone(),
            _file: file,
        };
        edit(dir, |s| {
            s.jobs.push(job);
            Ok(())
        })?;
        Ok(lease)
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
    pub fn record(&self, r: Record) -> Result<()> {
        self.change(|_, _| {
            let mut line = serde_json::to_vec(&r)?;
            line.push(b'\n');
            File::options()
                .create(true)
                .append(true)
                .open(self.dir.join("jobs.jsonl"))?
                .write_all(&line)?;
            Ok(())
        })
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let _ = edit(self.dir, |s| {
            s.jobs.retain(|j| j.id != self.id);
            Ok(())
        });
        let _ = fs::remove_file(live(self.dir, &self.id));
    }
}
impl State {
    pub fn preferred(&self, j: &Job) -> Vec<String> {
        let at = now();
        let mut names: Vec<_> = j
            .eligible
            .iter()
            .filter(|&n| j.retry_after.get(n).is_none_or(|t| *t <= at))
            .cloned()
            .collect();
        let avoided = |n: &String| {
            self.avoid
                .get(&j.project)
                .is_some_and(|m| m.contains_key(n))
        };
        if names
            .iter()
            .any(|n| !avoided(n) && !self.mine.contains_key(n))
        {
            names.retain(|n| !avoided(n))
        }
        names.sort_by_key(|n| !self.free.as_ref().is_some_and(|(k, _)| k == n));
        names
    }
    fn room(&self, pool: &Pool, name: &str, j: &Job) -> Option<u32> {
        if self.mine.contains_key(name) {
            return None;
        }
        let m = pool.machine.get(name)?;
        let mut used = 0u32;
        let mut slots = 0;
        let mut gpu = 0;
        for other in &self.jobs {
            if j.id == other.id {
                continue;
            }
            if other.machine.as_deref() == Some(name) || other.reserved.as_deref() == Some(name) {
                if (j.cuda && other.cuda)
                    || j.alone
                    || other.alone
                    || (!other.here
                        && !j.here
                        && other.project == j.project
                        && other.lane == j.lane)
                {
                    return None;
                }
                let cost = if other.reserved.as_deref() == Some(name) {
                    other.want.min(m.most.unwrap_or(m.threads))
                } else {
                    other.threads
                };
                used = used.saturating_add(cost);
                slots += 1;
                gpu += u32::from(other.gpu);
            } else if other.machine.is_none()
                && j.reserved.as_deref() != Some(name)
                && (other.owner && !j.owner
                    || other.owner == j.owner && (other.queued, &other.id) < (j.queued, &j.id))
                && self.preferred(other).iter().any(|n| n == name)
                && (other.alone || (!other.gpu || gpu < m.gpu_slots))
            {
                return None;
            }
        }
        let want = j.want.min(m.most.unwrap_or(m.threads)).min(m.threads);
        let left = m.threads.saturating_sub(used);
        (slots < m.slots && (!j.gpu || gpu < m.gpu_slots) && left >= want.div_ceil(2))
            .then_some(left.min(want))
    }
    pub fn choose(&self, pool: &Pool, j: &Job) -> Option<(String, u32)> {
        self.preferred(j)
            .into_iter()
            .find_map(|name| self.room(pool, &name, j).map(|threads| (name, threads)))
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
        self.jobs[i] = job.clone();
        Some(job)
    }
}
pub fn usual(log: &[Record], j: &Job, name: &str) -> Option<u64> {
    let mut times: Vec<_> = log
        .iter()
        .rev()
        .filter(|r| {
            r.job.machine.as_deref() == Some(name)
                && r.job.fingerprint == j.fingerprint
                && r.job.project == j.project
                && r.how == "passed"
                && now().saturating_sub(r.ended) < 14 * 86400000
        })
        .map(|r| r.run_ms)
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).copied()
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
pub fn control(home: &Path, pool: &Pool, action: Action, as_json: bool) -> Result<()> {
    let data = edit(home, |s| {
        Ok(match action {
            Action::Status { machine, threads } => {
                if let Some(m) = &machine {
                    pool.check(m)?
                }
                let machines:Vec<_>=pool.machine.iter()
                    .filter(|(n,_)|machine.as_ref().is_none_or(|k|k==*n))
                    .map(|(n,m)|{
                        let running:Vec<_>=s.jobs.iter().filter(|j|j.machine.as_ref()==Some(n)).collect();
                        let waiting=s.jobs.iter().filter(|j|j.machine.is_none()&&s.preferred(j).contains(n)).count();
                        json!({
                            "name":n, "enabled":m.enabled, "running":running.len(), "waiting":waiting,
                            "threads":running.iter().map(|j|j.threads).sum::<u32>(),
                            "capacity":m.threads,"mine":s.mine.get(n),
                            "free":s.free.as_ref().is_some_and(|(k,_)|k==n)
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
                json!({"machines":machines,"jobs":jobs})
            }
            Action::Mine(m) => {
                if let Some(n) = &m.machine {
                    pool.check(n)?;
                    if m.off {
                        s.mine.remove(n);
                    } else {
                        let until = expiry(m.hours)?;
                        let deadline = if m.now {
                            Some(now())
                        } else {
                            m.delay.map(|sec| now() + sec * 1000)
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
                let log = read_log(home)?;
                let jobs: Vec<_> = s
                    .jobs
                    .iter()
                    .filter(|j| {
                        m.machine.as_ref().is_none_or(|n| {
                            j.machine.as_ref() == Some(n)
                                || (j.machine.is_none() && j.eligible.contains(n))
                        })
                    })
                    .map(|j| {
                        outlook(
                            j,
                            &log,
                            j.machine.as_ref().and_then(|n| s.mine.get(n)?.deadline),
                        )
                    })
                    .collect();
                json!({"mine":s.mine,"jobs":jobs})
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
                json!({"free":s.free})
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
            Action::Ledger {
                hours,
                jobs,
                ends,
                reasons,
                files,
                repeats,
                machine,
            } => {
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
                let mut data = json!({"attempts":rows.len(),"run_ms":rows.iter().map(|r|r.run_ms).sum::<u64>(),"wait_ms":rows.iter().map(|r|r.job.started.unwrap_or(r.ended).saturating_sub(r.job.queued)).sum::<u64>()});
                if jobs {
                    data["jobs"] = json!(rows)
                }
                if ends {
                    data["ends"] = json!(counts)
                }
                if reasons {
                    data["reasons"] = json!(
                        rows.iter()
                            .filter_map(|r| r.job.why.as_ref())
                            .collect::<Vec<_>>()
                    )
                }
                if files {
                    data["files"] = json!({"send_ms":rows.iter().map(|r|r.send_ms).sum::<u64>(),"fetch_ms":rows.iter().map(|r|r.fetch_ms).sum::<u64>()})
                }
                if repeats {
                    data["repeats"] = json!(repeated)
                }
                data
            }
            _ => unreachable!(),
        })
    })?;
    output(data, as_json);
    Ok(())
}
