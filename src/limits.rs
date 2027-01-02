// Admission and interruption checks run on the machine doing the work.
use crate::*;
use std::{
    os::unix::process::CommandExt,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
#[derive(Default, Clone, Serialize, Deserialize, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub systemd_scope: bool,
    /// What one job may hold, in GB. A quarter as much again may be swapped out.
    pub job_memory_gb: Option<f64>,
    pub keep_awake: bool,
    pub qos: Option<String>,
    pub min_memory_percent: u32,
    pub min_disk_gb: u64,
    pub max_cache_gb: u64,
    pub mains_only: bool,
    /// Being on battery doesn't matter here.
    pub battery_ok: bool,
    pub battery_grace_secs: Option<u64>,
    pub max_heat: Option<u32>,
    pub away_secs: Option<u64>,
    pub present_slots: Option<u32>,
    pub beside: u32,
    pub max_restarts: Option<u32>,
    pub accepted_restart: Option<String>,
    pub cores: Option<f64>,
    pub max_jobs: Option<u32>,
    pub activity_file: Option<PathBuf>,
}
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Policy {
    pub limits: Limits,
    #[serde(default)]
    pub nested: bool,
    #[serde(default)]
    pub worker_account: bool,
    pub quick: bool,
    pub lid_ok: bool,
    pub normal: bool,
    pub away: bool,
    pub when_away: bool,
    pub free: bool,
    pub playing: Option<String>,
    #[serde(default)]
    pub project: String,
    pub old_locks: Option<String>,
    pub wait_ms: u64,
    pub limit: Option<u64>,
    /// This job's own limit, in place of the machine's.
    #[serde(default)]
    pub memory_gb: Option<f64>,
    pub gpu: bool,
    pub rank: u32,
}
#[derive(Default, Serialize, Deserialize, Debug, Clone)]
pub struct Reading {
    pub battery: bool,
    pub idle: u64,
    pub memory: u32,
    pub disk: u64,
    pub heat: u32,
    pub lid: bool,
    pub restarts: u32,
    pub boot: u64,
    pub playing: bool,
    pub unavailable: bool,
}
/// The questions under way, by their process groups. None of them is reaped
/// while this is locked, so each number is still theirs.
static ASKED: Mutex<Vec<i32>> = Mutex::new(vec![]);
fn asked(cmd: &mut Command) -> Option<std::process::Child> {
    let mut all = ASKED.lock().unwrap();
    let child = cmd.process_group(0).spawn().ok()?;
    all.push(child.id() as i32);
    Some(child)
}
/// How it ended, if it did.
fn answered(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    let mut all = ASKED.lock().unwrap();
    if !lifetime::exited(child.id()).ok()? {
        return None;
    }
    // With what it left running. Until it is reaped, the group is surely its own.
    hush(child.id() as i32);
    let status = child.try_wait().ok()??;
    all.retain(|p| *p != child.id() as i32);
    Some(status)
}
fn hush(group: i32) {
    unsafe { libc::kill(-group, libc::SIGKILL) };
}
/// Ends one that takes too long. One that hangs in the system can't be killed,
/// so nobody waits for it here.
fn give_up(mut child: std::process::Child) {
    let group = child.id() as i32;
    hush(group);
    thread::spawn(move || {
        while answered(&mut child).is_none() {
            thread::sleep(Duration::from_millis(50));
        }
    });
}
/// The longest that one question to the system may take.
const PROBE: Duration = Duration::from_secs(10);
/// What the command says. None: it failed, or took too long.
fn ask(cmd: &str, args: &[&str]) -> Option<String> {
    ask_within(PROBE, cmd, args)
}
fn ask_within(limit: Duration, cmd: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    // Several of these are in /usr/sbin, which a scheduled job's PATH may lack.
    let mut path = env::var_os("PATH").unwrap_or_default();
    path.push(":/usr/bin:/bin:/usr/sbin:/sbin:/usr/lib/wsl/lib");
    let start = Instant::now();
    let mut child = asked(
        Command::new(cmd)
            .env("PATH", path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut text = vec![];
        let _ = tx.send(out.read_to_end(&mut text).map(|_| text));
    });
    let text = rx.recv_timeout(limit);
    // It closes its output just before it ends.
    let mut nap = Duration::from_micros(200);
    while text.is_ok() && start.elapsed() < limit {
        if let Some(status) = answered(&mut child) {
            let text = text.ok()?.ok().filter(|_| status.success())?;
            return Some(String::from_utf8_lossy(&text).into_owned());
        }
        thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(10));
    }
    give_up(child);
    None
}
pub fn capture(cmd: &str, args: &[&str]) -> String {
    ask(cmd, args).unwrap_or_default()
}
fn number(s: &str, needle: &str) -> u64 {
    s.split_once(needle)
        .and_then(|(_, s)| {
            s.split(|c: char| !c.is_ascii_digit())
                .find(|x| !x.is_empty())
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}
fn rule(text: &str) -> Option<bool> {
    let mut child = asked(
        Command::new("sh")
            .args(["-c", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Some(result) = answered(&mut child) {
            return Some(result.success());
        }
        thread::sleep(Duration::from_millis(25));
    }
    give_up(child);
    eprintln!("cfleet: pause rule timed out; skipping it for one minute");
    None
}
/// A machine on battery starts nothing, unless the job says otherwise.
const CHARGER: &str =
    "the charger. The machine is on battery, and --on-battery starts the job anyway";
const MAINS_ONLY: &str = "the charger. The machine is set to run nothing on battery";
/// A stable word for what a job waits for.
pub fn code(why: &str) -> &'static str {
    match why {
        CHARGER | MAINS_ONLY => "on_battery",
        "thermal pressure" => "heat",
        "free memory" => "low_memory",
        "free disk" => "low_disk",
        "foreground application" => "in_use",
        _ => "owner_active",
    }
}
fn free(df: &str) -> Option<u64> {
    let kb = df.lines().nth(1)?.split_whitespace().nth(3)?;
    Some(kb.parse::<u64>().ok()? / 1_048_576)
}
/// What the disk has left, in GB. None: the system doesn't say.
pub fn free_gb() -> Option<u64> {
    free(&ask("df", &["-Pk", "."])?)
}
impl Reading {
    /// Before the first answer: on a Mac, as if on battery and in use.
    fn unknown(os: &str) -> Self {
        let mac = os == "macos";
        Self {
            battery: mac,
            idle: if mac { 0 } else { u64::MAX },
            ..Default::default()
        }
    }
    pub fn observe(l: &Limits) -> Self {
        Self::unknown(env::consts::OS).next(l)
    }
    /// The next reading. What the system doesn't answer stays as it was.
    fn next(&self, l: &Limits) -> Self {
        self.sample(l, env::consts::OS, Path::new("/"), ask)
    }
    // Keep the source of OS data replaceable without adding a production
    // environment override for power or activity checks.
    fn sample(
        &self,
        l: &Limits,
        os: &str,
        root: &Path,
        ask: impl Fn(&str, &[&str]) -> Option<String>,
    ) -> Self {
        let mut r = self.clone();
        if os == "macos" {
            if let Some(s) = ask("pmset", &["-g", "batt"]) {
                r.battery = !s.contains("AC Power")
            }
            if let Some(s) = ask("ioreg", &["-c", "IOHIDSystem", "-d", "4"]) {
                r.idle = number(&s, "HIDIdleTime") / 1_000_000_000
            }
            if let Some(s) = ask("ioreg", &["-r", "-k", "AppleClamshellState", "-d", "1"]) {
                r.lid = s.contains("\"AppleClamshellState\" = Yes")
            }
            if let Some(s) = ask(
                "notifyutil",
                &["-g", "com.apple.system.thermalpressurelevel"],
            ) {
                r.heat = s
                    .split_whitespace()
                    .last()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            }
            if l.min_memory_percent > 0
                && let Some(s) = ask("memory_pressure", &["-Q"])
            {
                r.memory = number(&s, "free percentage") as u32
            }
            if l.max_restarts.is_some() {
                if let Some(s) = ask("sysctl", &["-n", "kern.boottime"]) {
                    r.boot = number(&s, "sec =")
                }
                if let Some(s) = ask("ioreg", &["-r", "-c", "AGXAccelerator", "-d", "1", "-w0"]) {
                    r.restarts = number(&s, "recoveryCount") as u32
                }
            }
        } else if l.min_memory_percent > 0 {
            let info = fs::read_to_string(root.join("proc/meminfo")).unwrap_or_default();
            r.memory =
                (100 * number(&info, "MemAvailable:") / number(&info, "MemTotal:").max(1)) as u32;
        }
        if let Some(file) = &l.activity_file {
            let recent = fs::metadata(file)
                .and_then(|s| s.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d.as_secs() < 30);
            r.unavailable = !recent || !fs::read_to_string(file).is_ok_and(|s| s.trim() == "idle");
        }
        if l.min_disk_gb > 0
            && let Some(s) = ask("df", &["-Pk", "."])
        {
            r.disk = free(&s).unwrap_or(0)
        }
        r
    }
}
#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Decision {
    Run,
    Wait(&'static str),
    Stop,
}
impl Policy {
    /// GB this job may hold, where a scope can hold it to that.
    pub fn memory(&self) -> Option<f64> {
        (self.limits.systemd_scope && !self.nested)
            .then(|| self.memory_gb.or(self.limits.job_memory_gb))
            .flatten()
    }
    pub fn present(&self, r: &Reading) -> bool {
        !self.free && r.idle < self.limits.away_secs.unwrap_or(600)
    }
    pub fn decide(&self, r: &Reading, running: bool) -> Decision {
        use Decision::*;
        let l = &self.limits;
        if self.quick {
            return Run;
        }
        if r.unavailable {
            return if running {
                Stop
            } else {
                Wait("owner activity or missing heartbeat")
            };
        }
        if r.playing {
            return Wait("foreground application");
        }
        if self.gpu
            && l.max_restarts.is_some_and(|n| r.restarts > n)
            && l.accepted_restart.as_deref() != Some(&format!("{}:{}", r.boot, r.restarts))
        {
            return Stop;
        }
        if r.battery && (l.mains_only || (!running && !self.lid_ok && !l.battery_ok)) {
            return Wait(if l.mains_only { MAINS_ONLY } else { CHARGER });
        }
        if l.max_heat.is_some_and(|max| r.heat > max) {
            return Wait("thermal pressure");
        }
        if !running {
            if r.memory < l.min_memory_percent {
                return Wait("free memory");
            }
            if r.disk < l.min_disk_gb {
                return Wait("free disk");
            }
            if self.present(r) && (self.when_away || self.away && self.wait_ms < 1_800_000) {
                return Wait("owner activity");
            }
        }
        if self.present(r)
            && let Some(n) = l.present_slots
            && self.rank >= n
            && (self.gpu || self.rank >= n + l.beside || r.memory < l.min_memory_percent)
        {
            return Wait("owner capacity");
        }
        Run
    }
}
pub struct Monitor {
    policy: Policy,
    next: Instant,
    observe: Instant,
    rules: PathBuf,
    began: Instant,
    pub reading: Reading,
    decision: Decision,
    pause_since: Option<Instant>,
}
impl Monitor {
    pub fn new(policy: &Policy, base: &Path) -> Result<Self> {
        let rules = base.join("rules");
        mkdir(&rules)?;
        if !policy.quick && !policy.project.is_empty() {
            valid(&policy.project)?;
            let path = rules.join(&policy.project);
            if let Some(cmd) = &policy.playing {
                save(&path, cmd)?;
            } else if path.exists() {
                let _ = fs::remove_file(path);
            }
        }
        Ok(Self {
            policy: policy.clone(),
            next: Instant::now(),
            observe: Instant::now(),
            rules,
            began: Instant::now(),
            reading: Reading::unknown(env::consts::OS),
            decision: Decision::Run,
            pause_since: None,
        })
    }
    pub fn update(&mut self, running: bool) -> Decision {
        if Instant::now() >= self.next {
            // On macOS a reading starts several processes. Beside a running job
            // every three seconds is enough; the project's rule is asked each time.
            if Instant::now() >= self.observe {
                self.reading = self.reading.next(&self.policy.limits);
                self.observe = Instant::now() + Duration::from_secs(if running { 3 } else { 0 });
            }
            self.reading.playing = false;
            if !self.policy.quick {
                for file in fs::read_dir(&self.rules).into_iter().flatten().flatten() {
                    if file.file_name().as_encoded_bytes().starts_with(b".") {
                        continue;
                    }
                    let skip = file
                        .path()
                        .with_file_name(format!(".timeout-{}", file.file_name().to_string_lossy()));
                    if skip
                        .metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() < 60))
                    {
                        continue;
                    }
                    let Some(cmd) = fs::read(file.path())
                        .ok()
                        .and_then(|b| serde_json::from_slice::<String>(&b).ok())
                    else {
                        continue;
                    };
                    match rule(&cmd) {
                        Some(true) => {
                            self.reading.playing = true;
                            break;
                        }
                        Some(false) => (),
                        None => {
                            let _ = fs::write(skip, []);
                        }
                    }
                }
            }
            if self.began.elapsed() >= Duration::from_secs(1800) {
                self.policy.away = false
            }
            self.decision = self.policy.decide(&self.reading, running);
            if self.decision == Decision::Wait(MAINS_ONLY) && running {
                if self
                    .pause_since
                    .get_or_insert_with(Instant::now)
                    .elapsed()
                    .as_secs()
                    >= self.policy.limits.battery_grace_secs.unwrap_or(300)
                {
                    self.decision = Decision::Stop
                }
            } else {
                self.pause_since = None
            }
            self.next = Instant::now() + Duration::from_millis(850);
        }
        self.decision
    }
}
struct Latest {
    free: bool,
    rank: u32,
    decision: Decision,
    reading: Reading,
}
/// Looks after a running job on a thread of its own, so that a question the
/// system is slow to answer delays no stop. The last answer counts until then.
pub struct Watch {
    latest: Arc<Mutex<Latest>>,
    done: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}
impl Watch {
    /// `also`: what else to look at now and then.
    pub fn start(mut monitor: Monitor, mut also: impl FnMut() + Send + 'static) -> Self {
        let latest = Arc::new(Mutex::new(Latest {
            free: monitor.policy.free,
            rank: monitor.policy.rank,
            decision: monitor.decision,
            reading: monitor.reading.clone(),
        }));
        let done = Arc::new(AtomicBool::new(false));
        let (ours, end) = (latest.clone(), done.clone());
        let thread = thread::spawn(move || {
            while !end.load(Ordering::Relaxed) {
                also();
                {
                    let l = ours.lock().unwrap();
                    monitor.policy.free = l.free;
                    monitor.policy.rank = l.rank;
                }
                let decision = monitor.update(true);
                {
                    let mut l = ours.lock().unwrap();
                    l.decision = decision;
                    l.reading = monitor.reading.clone();
                }
                thread::sleep(Duration::from_millis(80));
            }
        });
        Self {
            latest,
            done,
            thread,
        }
    }
    pub fn refresh(&self, free: bool, rank: u32) {
        let mut l = self.latest.lock().unwrap();
        l.free = free;
        l.rank = rank;
    }
    pub fn decision(&self) -> Decision {
        self.latest.lock().unwrap().decision
    }
    pub fn reading(&self) -> Reading {
        self.latest.lock().unwrap().reading.clone()
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        // This process may end now, and nobody would give up on its questions.
        for _ in 0..200 {
            if self.thread.is_finished() {
                break;
            }
            for group in ASKED.lock().unwrap().iter() {
                hush(*group)
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
pub fn cpu_ticks() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    parse_ticks(&text)
}
fn parse_ticks(text: &str) -> Option<(u64, u64)> {
    let ticks: Vec<u64> = text
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|v| v.parse().ok())
        .collect::<Option<_>>()?;
    let total = ticks.iter().sum::<u64>();
    Some((total - ticks.get(3)? - ticks.get(4)?, total))
}
pub fn inspect() -> Value {
    let first = cpu_ticks();
    let reading = Reading::observe(&Limits {
        min_memory_percent: 1,
        min_disk_gb: 1,
        max_restarts: Some(0),
        ..Default::default()
    });
    let cores = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as u64;
    let (memory, busy) = if let Some((old, total)) = first {
        let memory = number(
            &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
            "MemTotal:",
        ) * 1024;
        thread::sleep(Duration::from_millis(300));
        let busy = cpu_ticks().map(|(n, t)| {
            cores as f64 * n.saturating_sub(old) as f64 / t.saturating_sub(total).max(1) as f64
        });
        (memory, busy)
    } else {
        let memory = capture("sysctl", &["-n", "hw.memsize"])
            .trim()
            .parse()
            .unwrap_or(0);
        let busy = capture("ps", &["-A", "-o", "%cpu="])
            .lines()
            .filter_map(|s| s.trim().parse::<f64>().ok())
            .sum::<f64>()
            / 100.;
        (memory, Some(busy.min(cores as f64)))
    };
    json!({"on":true,"cores":cores,"cores_used":busy,"memory":memory,
           "memory_used":memory/100*u64::from(100u32.saturating_sub(reading.memory)),"readings":reading})
}
pub fn probe(home: &Path, pool: &Pool, machines: &mut [Value]) {
    thread::scope(|scope| {
        for row in machines {
            let name = row["name"].as_str().unwrap();
            let m = &pool.machine[name];
            if !m.enabled {
                row["on"] = json!(false);
                continue;
            }
            scope.spawn(move || {
                let result = (|| -> Result<Value> {
                    if let Some(host) = &m.ssh {
                        let bin = worker::prepare(home, host, "probe", &m.os)?;
                        let out = files::ssh(host)
                            .arg(format!("exec {bin} __inspect"))
                            .output()?;
                        ensure!(out.status.success(), "no worker response");
                        Ok(serde_json::from_slice(&out.stdout)?)
                    } else {
                        Ok(inspect())
                    }
                })();
                match result {
                    Ok(Value::Object(fields)) => row.as_object_mut().unwrap().extend(fields),
                    _ => {
                        row["on"] = json!(false);
                        if let Some(host) = &m.ssh {
                            row["problem"] = json!(setup::why_offline(home, host, &m.os));
                        }
                    }
                }
            });
        }
    })
}

// Compare samples several seconds apart so a single short burst doesn't
// gate another job. Sample both on admission and during long running work.
pub fn sample_busy(base: &Path) -> Option<f64> {
    if cfg!(target_os = "macos") {
        let text = capture("ps", &["-A", "-o", "%cpu="]);
        if text.is_empty() {
            return None;
        }
        return Some(
            text.lines()
                .filter_map(|s| s.trim().parse::<f64>().ok())
                .sum::<f64>()
                / 100.,
        );
    }
    let lock = fs::File::options()
        .append(true)
        .create(true)
        .open(base.join("cpu-samples.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    let (busy, total) = cpu_ticks()?;
    let at = now();
    let p = base.join("cpu-samples.json");
    let mut rows: Vec<(u64, u64, u64)> = fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    rows.retain(|(t, _, _)| at.saturating_sub(*t) < 60_000);
    if rows
        .last()
        .is_none_or(|(t, _, _)| at.saturating_sub(*t) >= 4000)
    {
        rows.push((at, busy, total));
        let _ = save(&p, &rows);
    }
    let (_, b, t) = rows
        .iter()
        .rev()
        .find(|(t, _, _)| at.saturating_sub(*t) >= 4000)?;
    let cores = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1);
    Some(cores as f64 * busy.checked_sub(*b)? as f64 / total.checked_sub(*t)?.max(1) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Decision::*;
    #[test]
    fn signals() {
        let mut p = Policy::default();
        let mut r = Reading {
            idle: 900,
            memory: 60,
            disk: 50,
            battery: true,
            ..Default::default()
        };
        assert_eq!(p.decide(&r, false), Wait(CHARGER));
        assert_eq!(p.decide(&r, true), Run);
        p.limits.battery_ok = true;
        assert_eq!(p.decide(&r, false), Run);
        p.limits.battery_ok = false;
        p.lid_ok = true;
        assert_eq!(p.decide(&r, false), Run);
        p.limits.mains_only = true;
        assert_eq!(p.decide(&r, true), Wait(MAINS_ONLY));
        r.battery = false;
        p.limits.min_memory_percent = 65;
        assert_eq!(p.decide(&r, false), Wait("free memory"));
        p.limits.min_memory_percent = 40;
        p.limits.min_disk_gb = 55;
        assert_eq!(p.decide(&r, false), Wait("free disk"));
        p.limits.min_disk_gb = 0;
        p.when_away = true;
        r.idle = 0;
        assert_eq!(p.decide(&r, false), Wait("owner activity"));
        p.free = true;
        assert_eq!(p.decide(&r, false), Run);
        p.limits.max_heat = Some(1);
        r.heat = 2;
        assert_eq!(p.decide(&r, true), Wait("thermal pressure"));
    }
    #[test]
    fn presence_and_graphics() {
        let mut p = Policy {
            rank: 1,
            limits: Limits {
                present_slots: Some(1),
                beside: 1,
                max_restarts: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut r = Reading::default();
        assert_eq!(p.decide(&r, true), Run);
        p.gpu = true;
        assert_eq!(p.decide(&r, true), Wait("owner capacity"));
        r.idle = 900;
        r.restarts = 1;
        assert_eq!(p.decide(&r, false), Stop);
        p.limits.accepted_restart = Some("0:1".into());
        assert_eq!(p.decide(&r, false), Run);
        r.boot = 1;
        assert_eq!(p.decide(&r, false), Stop);
    }

    #[test]
    fn darwin_commands_and_restart_reports_drive_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut policy = Policy {
            gpu: true,
            limits: Limits {
                min_memory_percent: 20,
                min_disk_gb: 4,
                max_heat: Some(1),
                max_restarts: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let sample = |power: &str, heat: &str| {
            Reading::unknown("macos").sample(&policy.limits, "macos", tmp.path(), |cmd, args| {
                Some(match (cmd,args) {
                ("ioreg",["-r","-c","AGXAccelerator","-d","1","-w0"])=>r#""recoveryCount"=1"#,
                ("pmset",["-g","batt"]) => power,
                ("ioreg",["-c","IOHIDSystem","-d","4"]) => r#""HIDIdleTime" = 720345600000"#,
                ("ioreg",["-r","-k","AppleClamshellState","-d","1"]) => r#""AppleClamshellState" = Yes"#,
                ("notifyutil", ["-g","com.apple.system.thermalpressurelevel"]) => heat,
                ("memory_pressure",["-Q"]) => "System-wide memory free percentage: 42%",
                ("sysctl",["-n","kern.boottime"]) => "{ sec = 100, usec = 42 }",
                ("df",["-Pk","."]) => "Filesystem 1024-blocks Used Available Capacity Mounted on\nfixture 10485760 2097152 8388608 20% /",
                _=>panic!("unexpected {cmd} {args:?}")
            }.into())
            })
        };
        let on_battery = sample("Now drawing from 'Battery Power'", "level 0");
        let hot = sample("Now drawing from 'AC Power'", "level 2");
        let normal = sample("Now drawing from 'AC Power'", "level 0");
        assert!(on_battery.lid && on_battery.battery);
        assert_eq!(
            (
                normal.idle,
                normal.memory,
                normal.disk,
                normal.boot,
                normal.restarts
            ),
            (720, 42, 8, 100, 1)
        );
        assert_eq!(policy.decide(&normal, false), Stop);
        policy.limits.accepted_restart = Some("100:1".into());
        assert_eq!(policy.decide(&on_battery, false), Wait(CHARGER));
        assert_eq!(policy.decide(&hot, true), Wait("thermal pressure"));
        assert_eq!(policy.decide(&normal, false), Run);
        // What gets no answer stays as it was, and is at first the worst.
        let silent = |r: &Reading| r.sample(&policy.limits, "macos", tmp.path(), |_, _| None);
        assert_eq!(policy.decide(&silent(&normal), false), Run);
        assert_eq!(policy.decide(&silent(&hot), true), Wait("thermal pressure"));
        assert_eq!(
            policy.decide(&silent(&Reading::unknown("macos")), false),
            Wait(CHARGER)
        );
    }
    #[test]
    fn a_question_that_hangs_is_given_up() {
        let brief = Duration::from_millis(300);
        let start = Instant::now();
        assert_eq!(ask_within(brief, "sleep", &["30"]), None);
        // It closes its output and goes on.
        assert_eq!(
            ask_within(brief, "sh", &["-c", "echo a; exec >&-; sleep 30"]),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(ask("sh", &["-c", "echo a"]).as_deref(), Some("a\n"));
        assert_eq!(ask("sh", &["-c", "echo a; exit 1"]), None);
        // More than a pipe holds.
        let long = ask("sh", &["-c", "yes | head -c 300000"]).unwrap();
        assert_eq!(long.len(), 300_000);
    }

    #[test]
    fn linux_procfs_and_stale_activity_drive_policy() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("proc")).unwrap();
        fs::write(
            tmp.path().join("proc/meminfo"),
            "MemTotal: 100000 kB\nMemAvailable: 27000 kB\n",
        )
        .unwrap();
        let file = tmp.path().join("activity");
        fs::write(&file, "idle").unwrap();
        let policy = Policy {
            limits: Limits {
                min_memory_percent: 30,
                activity_file: Some(file.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let sample = || {
            Reading::unknown("linux").sample(&policy.limits, "linux", tmp.path(), |cmd, _| {
                panic!("unexpected {cmd}")
            })
        };
        assert_eq!(sample().memory, 27);
        assert_eq!(policy.decide(&sample(), false), Wait("free memory"));
        fs::File::open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        assert_eq!(policy.decide(&sample(), true), Stop);
        assert_eq!(
            parse_ticks("cpu  12 1 4 75 5 0 2 1 100 0\ncpu0 1"),
            Some((20, 100))
        );
        assert_eq!(parse_ticks("cpu  12 no 4 75 5"), None);
    }
}
