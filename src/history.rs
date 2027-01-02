// Estimates are keyed by normalized commands. Keep exact fingerprints separately
// so that repeat detection never conflates different invocations.
use crate::*;
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Estimate {
    pub usual_ms: Option<u64>,
    pub jobs: usize,
    pub cores: f64,
    pub peak_mb: u64,
    /// What the choice of machine goes by. Missing where nothing is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<speed::Expect>,
    #[serde(default)]
    pub tried: usize,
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
/// How far back records say something about the next run.
pub const MEMORY: u64 = 14 * 86_400_000;
fn related(r: &Record, j: &Job, name: &str) -> bool {
    r.job.machine.as_deref() == Some(name)
        && r.job.project == j.project
        && r.how == "passed"
        && !r.job.quick
        && now().saturating_sub(r.ended) < MEMORY
}
fn percentile(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    values.get(values.len() * 3 / 4).copied()
}
/// Whether what it built is still there.
pub fn leaves_files(r: &Record) -> bool {
    r.run_ms > 0
        && !matches!(
            r.how.as_str(),
            "not sent" | "graphics unavailable" | "lost" | "disconnected"
        )
}
/// Where the lane was last built, if that ended within so many milliseconds. A
/// run that failed counts too: what it built is still there. One that only
/// looked, never started or lost its machine does not, nor one in another folder.
pub fn built(log: &[Record], j: &Job, within: u64) -> Option<String> {
    let at = now();
    log.iter()
        .rev()
        .find(|r| {
            r.job.project == j.project
                && r.job.lane == j.lane
                && at.saturating_sub(r.ended) < within
                && !r.job.quick
                && !r.job.here
                // `queue` sends no files. It works in a folder of the caller's.
                && !r.job.files.is_empty()
                && leaves_files(r)
        })?
        .job
        .machine
        .clone()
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
        ..Default::default()
    }
}
pub fn forecast(s: &State, pool: &Pool, j: &Job, name: &str) -> u64 {
    start(s, pool, j, name).0
}
/// How long it waits there, and the cores that others keep busy by then.
fn start(s: &State, pool: &Pool, j: &Job, name: &str) -> (u64, f64) {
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
            .and_then(|e| e.usual_ms.or(e.expect.as_ref().map(|e| e.ms(0.) as u64)))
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
    let mut cores = 0.;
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
                cores = on.iter().map(|(_, _, o)| o.cores(name)).sum();
                on.push((elapsed + length, want.min(free), job));
                break;
            }
            elapsed = on.iter().map(|x| x.0).min().unwrap();
        }
    }
    (elapsed, cores)
}
pub fn placement(s: &State, pool: &Pool, j: &Job, reasons: &Map<String, String>) -> Value {
    let goes = s.choose(pool, j).map(|v| v.0);
    let usual: Map<_, _> = j.estimates.iter().map(|(k, e)| (k, e.usual_ms)).collect();
    let machines: Vec<_> = pool
        .machine
        .iter()
        .map(|(n, m)| {
            let e = j.estimates.get(n);
            let (wait, busy) = start(s, pool, j, n);
            let expect = e
                .and_then(|e| e.expect.as_ref())
                .map(|e| e.ms(busy) as u64);
            let can = j.eligible.contains(n);
            json!({"name":n,"can":can,"why":reasons.get(n),"enabled":m.enabled,
        "on":if m.ssh.is_none(){Some(true)}else{None},
        "free":can&&s.room(pool,n,j).is_some(),"wait":wait.div_ceil(1000),
        "running":s.jobs.iter().filter(|o|o.machine.as_ref()==Some(n)).count(),
        "waiting":s.jobs.iter().filter(|o|o.machine.is_none()&&o.eligible.contains(n)).count(),
        "usual":e.and_then(|e|e.usual_ms.map(|t|t.div_ceil(1000))),"jobs":e.map_or(0,|e|e.jobs),
        "expect":expect.map(|ms|ms.div_ceil(1000)),"basis":e.and_then(|e|e.expect.as_ref()).map(|e|e.basis),
        "finish":expect.filter(|_|can).map(|ms|wait.saturating_add(ms).div_ceil(1000)),
        "mine_until":s.mine.get(n).map(|h|h.until/1000),
        "avoid_until":s.avoid.get(&j.project).and_then(|v|v.get(n)).map(|h|h.until/1000)})
        })
        .collect();
    json!({"at":now()/1000,"machines":machines,"goes":goes,"machine":goes,"eligible":j.eligible,"excluded":reasons,"mine":s.mine,
        "needs":if j.cuda{"cuda"}else if j.alone{"timing"}else if j.gpu{"draw"}else{"cpu"},
        "avoid":s.avoid.get(&j.project),"usual_ms":usual,"remote_probed":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_counts_as_built() {
        let run = |machine: &str, how: &str| Record {
            job: Job {
                project: "p".into(),
                lane: "l".into(),
                machine: Some(machine.into()),
                files: "sent".into(),
                ..Default::default()
            },
            ended: now(),
            how: how.into(),
            run_ms: 1,
            ..serde_json::from_value(json!({
                "id":"","project":"","lane":"","label":"","who":null,"eligible":[],"want":1,
                "gpu":false,"alone":false,"owner":false,"here":false,"queued":0,"started":null,
                "machine":null,"threads":1,"attempt":1,"reserved":null,"why":null,
                "fingerprint":"","files":"","retry_after":{},
                "ended":0,"how":"","code":0,"send_ms":0,"fetch_ms":0,"run_ms":0
            }))
            .unwrap()
        };
        let next = run("", "").job;
        let last = |r: Record| built(&[run("old", "passed"), r], &next, MEMORY).unwrap();
        for how in ["passed", "failed", "timeout", "out of memory", "cancelled"] {
            assert_eq!(last(run("new", how)), "new", "{how}");
        }
        for how in ["not sent", "graphics unavailable", "lost", "disconnected"] {
            assert_eq!(last(run("new", how)), "old", "{how}");
        }
        let but = |change: fn(&mut Record)| {
            let mut r = run("new", "passed");
            change(&mut r);
            last(r)
        };
        assert_eq!(but(|r| r.job.quick = true), "old");
        assert_eq!(but(|r| r.job.here = true), "old");
        assert_eq!(but(|r| r.job.files.clear()), "old");
        assert_eq!(but(|r| r.run_ms = 0), "old");
        assert_eq!(but(|r| r.ended -= MEMORY), "old");
        assert_eq!(but(|r| r.job.lane = "other".into()), "old");
        assert_eq!(but(|r| r.job.project = "other".into()), "old");
        assert_eq!(built(&[], &next, MEMORY), None);
    }
}
