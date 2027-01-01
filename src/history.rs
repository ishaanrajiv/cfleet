// Estimates are keyed by normalized commands. Keep exact fingerprints separately
// so that repeat detection never conflates different invocations.
use crate::*;
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Estimate {
    pub usual_ms: Option<u64>,
    pub jobs: usize,
    pub cores: f64,
    pub peak_mb: u64,
}
pub fn family(cmd: &str) -> String {
    use std::sync::LazyLock;
    static RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\{threads\}|\b[0-9a-f]{7,40}\b|[0-9]+").unwrap());
    files::hash(
        RE.replace_all(&cmd.split_whitespace().collect::<Vec<_>>().join(" "), "#")
            .chars()
            .take(60)
            .collect::<String>()
            .as_bytes(),
    )
}
fn related(r: &Record, j: &Job, name: &str) -> bool {
    r.job.machine.as_deref() == Some(name)
        && r.job.project == j.project
        && r.how == "passed"
        && !r.job.quick
        && now().saturating_sub(r.ended) < 14 * 86400000
}
fn percentile(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    values.get(values.len() * 3 / 4).copied()
}
pub fn estimate(log: &[Record], j: &Job, name: &str) -> Estimate {
    let samples: Vec<_> = log
        .iter()
        .rev()
        .filter(|r| {
            related(r, j, name)
                && (r.job.fingerprint == j.fingerprint
                    || !j.family.is_empty() && r.job.family == j.family)
        })
        .collect();
    let mut times: Vec<_> = samples.iter().map(|r| r.run_ms).collect();
    times.sort_unstable();
    let usual_ms = if times.is_empty() {
        None
    } else {
        Some(times[times.len() / 2].midpoint(times[(times.len() - 1) / 2]))
    };
    let mut costs: Vec<_> = samples.iter().copied().take(10).collect();
    if costs.is_empty() {
        costs = log
            .iter()
            .rev()
            .filter(|r| related(r, j, name) && r.job.lane == j.lane && r.job.gpu == j.gpu)
            .take(10)
            .collect()
    }
    let cores = percentile(
        costs
            .iter()
            // Older records of a job that may draw leave out its simulators.
            .filter(|r| !r.job.gpu || r.simulators.is_some())
            .filter_map(|r| {
                let active = r.run_ms.saturating_sub(r.paused_ms);
                (active >= 5000).then(|| r.cpu_ms * 1000 / active)
            })
            .collect(),
    )
    .unwrap_or(4000)
    .max(200) as f64
        / 1000.;
    let peak_mb =
        percentile(costs.iter().map(|r| r.peak_mb).filter(|m| *m > 0).collect()).unwrap_or(3072);
    Estimate {
        usual_ms,
        jobs: times.len(),
        cores,
        peak_mb,
    }
}
pub fn forecast(s: &State, pool: &Pool, j: &Job, name: &str) -> u64 {
    let m = &pool.machine[name];
    let at = now();
    let mut elapsed = s
        .mine
        .get(name)
        .filter(|_| s.blocked(j, name))
        .map_or(0, |h| h.until.saturating_sub(at));
    let mut on = vec![];
    let mut waiting = vec![];
    let order = |x: &Job| (!x.owner, x.queued, x.id.clone());
    for o in &s.jobs {
        if o.id == j.id || o.quick {
            continue;
        }
        let duration = o
            .estimates
            .get(name)
            .and_then(|e| e.usual_ms)
            .unwrap_or(60000);
        if o.machine.as_deref() == Some(name) {
            let left = duration
                .saturating_sub(at.saturating_sub(o.started.unwrap_or(at)))
                .max(15000);
            on.push((left, o.threads, o));
        } else if o.machine.is_none()
            && !s.blocked(o, name)
            && order(o) < order(j)
            && s.preferred(o).iter().any(|n| n == name)
        {
            waiting.push((o, duration))
        }
    }
    waiting.sort_by_key(|(o, _)| order(o));
    waiting.push((j, 0));
    for (job, length) in waiting {
        let want = job.want.min(m.most.unwrap_or(m.threads)).min(m.threads);
        loop {
            on.retain(|(t, _, _)| *t > elapsed);
            let free = m
                .threads
                .saturating_sub(on.iter().map(|(_, n, _)| n).sum::<u32>());
            let busy = on.iter().any(|(_, _, o)| {
                job.alone
                    || o.alone
                    || (job.cuda && o.gpu || job.gpu && o.cuda)
                    || !job.here && !o.here && o.project == job.project && o.lane == job.lane
            });
            if on.is_empty()
                || (!busy
                    && free >= want.div_ceil(2)
                    && on.len() < m.slots as usize
                    && (!job.gpu
                        || on.iter().filter(|(_, _, o)| o.gpu).count() < m.gpu_slots as usize))
            {
                on.push((elapsed + length, want.min(free), job));
                break;
            }
            elapsed = on.iter().map(|x| x.0).min().unwrap();
        }
    }
    elapsed
}
pub fn placement(s: &State, pool: &Pool, j: &Job, reasons: &Map<String, String>) -> Value {
    let goes = s.choose(pool, j).map(|v| v.0);
    let usual: Map<_, _> = j.estimates.iter().map(|(k, e)| (k, e.usual_ms)).collect();
    let machines: Vec<_> = pool
        .machine
        .iter()
        .map(|(n, m)| {
            let e = j.estimates.get(n);
            let wait = forecast(s, pool, j, n);
            let can = j.eligible.contains(n);
            json!({"name":n,"can":can,"why":reasons.get(n),"enabled":m.enabled,
        "on":if m.ssh.is_none(){Some(true)}else{None},
        "free":can&&s.room(pool,n,j).is_some(),"wait":wait.div_ceil(1000),
        "running":s.jobs.iter().filter(|o|o.machine.as_ref()==Some(n)).count(),
        "waiting":s.jobs.iter().filter(|o|o.machine.is_none()&&o.eligible.contains(n)).count(),
        "usual":e.and_then(|e|e.usual_ms.map(|t|t.div_ceil(1000))),"jobs":e.map_or(0,|e|e.jobs),
        "mine_until":s.mine.get(n).map(|h|h.until/1000),
        "avoid_until":s.avoid.get(&j.project).and_then(|v|v.get(n)).map(|h|h.until/1000)})
        })
        .collect();
    json!({"at":now()/1000,"machines":machines,"goes":goes,"machine":goes,"eligible":j.eligible,"excluded":reasons,"mine":s.mine,
        "needs":if j.cuda{"cuda"}else if j.alone{"timing"}else if j.gpu{"draw"}else{"cpu"},
        "avoid":s.avoid.get(&j.project),"usual_ms":usual,"remote_probed":false})
}
