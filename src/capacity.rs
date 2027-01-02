// Each worker independently checks allocations. The lock owner is the process
// supervising the command, so a dead submitter cannot release a running slot.
use crate::*;
use fs::File;
#[derive(Serialize, Deserialize, Clone)]
pub struct Demand {
    #[serde(default)]
    cpus: Vec<usize>,
    threads: u32,
    slots: u32,
    total: u32,
    gpu_slots: u32,
    cores: f64,
    peak_mb: u64,
    alone: bool,
    cuda: bool,
    gpu: bool,
    quick: bool,
}
impl Demand {
    pub fn new(m: &Machine, j: &Job, name: &str) -> Self {
        let estimate = j.estimates.get(name);
        Self {
            cpus: vec![],
            threads: j.threads,
            slots: m.slots,
            total: m.threads,
            gpu_slots: m.gpu_slots,
            cores: estimate.map_or(4., |e| e.cores).min(j.threads as f64),
            peak_mb: estimate.map_or(3072, |e| e.peak_mb),
            alone: j.alone,
            cuda: j.cuda,
            gpu: j.gpu,
            quick: j.quick,
        }
    }
    fn fits(&self, others: &[Self], limits: &limits::Limits, busy: Option<f64>) -> bool {
        if others.iter().any(|o| o.alone) {
            return false;
        }
        if self.alone && !self.quick && !others.is_empty() {
            return false;
        }
        if self.quick {
            return others.iter().filter(|o| o.quick).count() < 2;
        }
        let mut n = 0;
        let mut gpu = 0;
        let mut used = 0;
        let mut cores = self.cores;
        for o in others.iter().filter(|o| !o.quick) {
            if self.cuda && o.gpu || self.gpu && o.cuda {
                return false;
            }
            n += 1;
            gpu += u32::from(o.gpu);
            used += o.threads;
            cores += o.cores;
        }
        if self.gpu && gpu >= self.gpu_slots {
            return false;
        }
        if n < self.slots && used + self.threads <= self.total {
            return true;
        }
        let adaptive = limits
            .cores
            .is_some_and(|max| cores.max(busy.unwrap_or(0.) + self.cores) <= max)
            && n < limits.max_jobs.unwrap_or(self.slots);
        if adaptive && limits.min_memory_percent > 0 {
            let reading = limits::Reading::observe(limits);
            if reading.memory <= limits.min_memory_percent {
                return false;
            }
            if let Ok(info) = fs::read_to_string("/proc/meminfo") {
                let total = info
                    .lines()
                    .find(|s| s.starts_with("MemTotal:"))
                    .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
                    .unwrap_or(0)
                    / 1024;
                if total * u64::from(reading.memory - limits.min_memory_percent) / 100
                    < self.peak_mb
                {
                    return false;
                }
            }
        }
        adaptive
    }
}
pub struct Permit {
    _file: File,
    pub cpus: Vec<usize>,
    _legacy: Vec<File>,
    path: PathBuf,
}
impl Drop for Permit {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
impl Permit {
    pub fn acquire(base: &Path, req: &worker::Request) -> Result<Option<Self>> {
        Self::reserve(base, &req.key, &req.demand, &req.policy)
    }
    pub fn reserve(
        base: &Path,
        key: &str,
        demand: &Demand,
        policy: &limits::Policy,
    ) -> Result<Option<Self>> {
        valid(key)?;
        let dir = base.join("active");
        mkdir(&dir)?;
        let mutex = File::options()
            .append(true)
            .create(true)
            .open(base.join("admission"))?;
        mutex.lock()?;
        let mut active = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let file = match File::open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            match file.try_lock() {
                Ok(()) => {
                    let _ = fs::remove_file(path);
                }
                Err(fs::TryLockError::WouldBlock) => active.push(serde_json::from_reader(file)?),
                Err(e) => return Err(e.into()),
            }
        }
        let busy = if policy.limits.cores.is_some() {
            limits::sample_busy(base)
        } else {
            None
        };
        if !demand.fits(&active, &policy.limits, busy) {
            return Ok(None);
        }
        let mut legacy = Vec::new();
        if !demand.quick
            && let Some(prefix) = &policy.old_locks
        {
            let Some(quiet) = try_legacy(prefix, "quiet")? else {
                return Ok(None);
            };
            for slot in ["1", "2", "3"] {
                if let Some(file) = try_legacy(prefix, slot)? {
                    legacy.push(file);
                    if !demand.alone {
                        break;
                    }
                } else if demand.alone {
                    return Ok(None);
                }
            }
            if legacy.is_empty() {
                return Ok(None);
            }
            if demand.alone {
                legacy.push(quiet)
            }
        }
        let path = dir.join(key);
        let mut file = File::create_new(&path)?;
        file.lock()?;
        let mut allocation = demand.clone();
        allocation.cpus = allocate(available(), &active, demand.threads);
        file.write_all(&serde_json::to_vec(&allocation)?)?;
        Ok(Some(Self {
            _file: file,
            cpus: allocation.cpus,
            path,
            _legacy: legacy,
        }))
    }
}

// Older queue clients unlink the file before releasing the lock. Verify
// that the acquired descriptor still names the current file.
fn try_legacy(prefix: &str, slot: &str) -> Result<Option<File>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = format!("{prefix}-{slot}.lock");
    let f = File::options()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    match f.try_lock() {
        Ok(()) => (),
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let held = f.metadata()?;
    Ok(fs::symlink_metadata(&path)
        .is_ok_and(|now| (held.dev(), held.ino()) == (now.dev(), now.ino()))
        .then_some(f))
}

#[cfg(target_os = "linux")]
fn available() -> Vec<usize> {
    unsafe {
        let mut mask: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) != 0 {
            return vec![];
        }
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&i| libc::CPU_ISSET(i, &mask))
            .collect()
    }
}
#[cfg(not(target_os = "linux"))]
fn available() -> Vec<usize> {
    vec![]
}

fn allocate(mut cpus: Vec<usize>, active: &[Demand], threads: u32) -> Vec<usize> {
    // All reservations are serialized by the per-worker admission mutex.
    cpus.sort_by_cached_key(|cpu| active.iter().filter(|job| job.cpus.contains(cpu)).count());
    cpus.truncate(threads as usize);
    cpus
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn affinity_is_disjoint_and_live_demand_can_block_extra_jobs() {
        let template = Demand {
            cpus: vec![],
            threads: 4,
            slots: 1,
            total: 16,
            gpu_slots: 1,
            cores: 0.5,
            peak_mb: 64,
            alone: false,
            cuda: false,
            gpu: false,
            quick: false,
        };
        let mut live = vec![];
        for _ in 0..4 {
            let cpus = allocate((2..18).collect(), &live, 4);
            assert_eq!(cpus.len(), 4);
            assert!(
                live.iter()
                    .all(|o| o.cpus.iter().all(|n| !cpus.contains(n)))
            );
            live.push(Demand {
                cpus,
                ..template.clone()
            });
        }
        let limits = limits::Limits {
            cores: Some(4.),
            max_jobs: Some(5),
            ..Default::default()
        };
        let quick = Demand {
            quick: true,
            ..template.clone()
        };
        let alone = Demand {
            alone: true,
            ..template.clone()
        };
        assert!(template.fits(std::slice::from_ref(&quick), &limits, None));
        assert!(!alone.fits(std::slice::from_ref(&quick), &limits, None));
        assert!(!quick.fits(std::slice::from_ref(&alone), &limits, None));
        assert!(alone.fits(&[], &limits, None));
        assert!(template.fits(&live, &limits, Some(1.)));
        assert!(!template.fits(&live, &limits, Some(3.8)));
    }
}
