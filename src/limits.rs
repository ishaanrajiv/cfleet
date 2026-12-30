// Admission and interruption checks run on the machine doing the work.
use crate::*;
use std::{os::unix::process::CommandExt, process::Stdio, time::Instant};
#[derive(Default, Clone, Serialize, Deserialize, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub min_memory_percent: u32,
    pub min_disk_gb: u64,
    pub max_cache_gb: u64,
    pub mains_only: bool,
    pub battery_grace_secs: Option<u64>,
    pub max_heat: Option<u32>,
    pub away_secs: Option<u64>,
    pub present_slots: Option<u32>,
    pub beside: u32,
    pub max_restarts: Option<u32>,
    pub accepted_restart: Option<String>,
    pub cores: Option<f64>,
    pub max_jobs: Option<u32>,
}
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Policy {
    pub limits: Limits,
    pub quick: bool,
    pub lid_ok: bool,
    pub normal: bool,
    pub away: bool,
    pub when_away: bool,
    pub free: bool,
    pub playing: Option<String>,
    pub wait_ms: u64,
    pub limit: Option<u64>,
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
}
fn capture(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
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
    let mut child = Command::new("sh")
        .args(["-c", text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(result)) = child.try_wait() {
            return Some(result.success());
        }
        thread::sleep(Duration::from_millis(25));
    }
    // Our child is the leader and hasn't been reaped.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    eprintln!("cfleet: pause rule timed out; skipping it for one minute");
    None
}
impl Reading {
    pub fn observe(l: &Limits) -> Self {
        let mut r = Self {
            idle: u64::MAX,
            ..Default::default()
        };
        if cfg!(target_os = "macos") {
            r.battery = !capture("pmset", &["-g", "batt"]).contains("AC Power");
            r.idle = number(
                &capture("ioreg", &["-c", "IOHIDSystem", "-d", "4"]),
                "HIDIdleTime",
            ) / 1_000_000_000;
            r.lid = capture("ioreg", &["-r", "-k", "AppleClamshellState", "-d", "1"])
                .contains("\"AppleClamshellState\" = Yes");
            r.heat = capture(
                "notifyutil",
                &["-g", "com.apple.system.thermalpressurelevel"],
            )
            .split_whitespace()
            .last()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
            if l.min_memory_percent > 0 {
                r.memory = number(&capture("memory_pressure", &["-Q"]), "free percentage") as u32
            }
            if l.max_restarts.is_some() {
                r.boot = number(&capture("sysctl", &["-n", "kern.boottime"]), "sec =");
                r.restarts = fs::read_dir("/Library/Logs/DiagnosticReports")
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|f| {
                        f.file_name().to_string_lossy().contains("gpuRestart")
                            && f.metadata().and_then(|m| m.modified()).is_ok_and(|d| {
                                d.duration_since(UNIX_EPOCH)
                                    .is_ok_and(|t| t.as_secs() >= r.boot)
                            })
                    })
                    .count() as u32;
            }
        } else if l.min_memory_percent > 0 {
            let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
            r.memory =
                (100 * number(&info, "MemAvailable:") / number(&info, "MemTotal:").max(1)) as u32;
        }
        if l.min_disk_gb > 0 {
            r.disk = capture("df", &["-Pk", "."])
                .lines()
                .nth(1)
                .and_then(|line| line.split_whitespace().nth(3))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
                / 1_048_576
        }
        r
    }
}
#[derive(PartialEq, Debug)]
pub enum Decision {
    Run,
    Wait(&'static str),
    Stop,
}
impl Policy {
    pub fn present(&self, r: &Reading) -> bool {
        !self.free && r.idle < self.limits.away_secs.unwrap_or(600)
    }
    pub fn decide(&self, r: &Reading, running: bool) -> Decision {
        use Decision::*;
        let l = &self.limits;
        if self.quick {
            return Run;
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
        if r.battery && (l.mains_only || (!running && !self.lid_ok)) {
            return Wait("battery");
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
    skip_until: Instant,
    pub reading: Reading,
    decision: Decision,
    pause_since: Option<Instant>,
}
impl Monitor {
    pub fn new(policy: &Policy) -> Self {
        Self {
            policy: policy.clone(),
            next: Instant::now(),
            skip_until: Instant::now(),
            reading: Reading::default(),
            decision: Decision::Run,
            pause_since: None,
        }
    }
    pub fn update(&mut self, running: bool) -> &Decision {
        if Instant::now() >= self.next {
            self.reading = Reading::observe(&self.policy.limits);
            if let Some(cmd) = &self.policy.playing
                && Instant::now() >= self.skip_until
            {
                if let Some(playing) = rule(cmd) {
                    self.reading.playing = playing
                } else {
                    self.skip_until = Instant::now() + Duration::from_secs(60)
                }
            }
            self.decision = self.policy.decide(&self.reading, running);
            if matches!(self.decision, Decision::Wait("battery")) && running {
                if self
                    .pause_since
                    .get_or_insert_with(Instant::now)
                    .elapsed()
                    .as_secs()
                    >= self.policy.limits.battery_grace_secs.unwrap_or(120)
                {
                    self.decision = Decision::Stop
                }
            } else {
                self.pause_since = None
            }
            self.next = Instant::now() + Duration::from_millis(850);
        }
        &self.decision
    }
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
        assert_eq!(p.decide(&r, false), Wait("battery"));
        assert_eq!(p.decide(&r, true), Run);
        p.lid_ok = true;
        assert_eq!(p.decide(&r, false), Run);
        p.limits.mains_only = true;
        assert_eq!(p.decide(&r, true), Wait("battery"));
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
}
