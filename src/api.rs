// The documents of the API. `cfleet api <path>` and `cfleet serve` give the same
// ones, and only read. Names say their unit, times are RFC 3339 in UTC, and what
// isn't known is null. openapi.json describes every field: change both together.
use crate::{limits::Decision, vitals::Vitals, *};

pub const OPENAPI: &str = include_str!("openapi.json");
/// Path, its parameters, and what it is for.
const PATHS: &[(&str, &[&str], &str)] = &[
    (
        "status",
        &[],
        "Everything about now: machines, jobs, reservations. Start here",
    ),
    (
        "machines",
        &[],
        "Connection, CPU, memory, disk, network, power, heat, graphics and queue of each machine",
    ),
    ("machines/{name}", &[], "One of them"),
    (
        "jobs",
        &["machine", "project", "state"],
        "What runs and waits, what it uses, why it waits and when it should start or end",
    ),
    (
        "history",
        &["hours", "machine", "project", "limit"],
        "Runs that ended, newest first",
    ),
    (
        "usage",
        &["hours", "machine", "project"],
        "Totals per machine, project, outcome and hour, for charts",
    ),
    (
        "samples",
        &["minutes", "machine"],
        "Recent readings of each machine, for charts. Needs cfleet serve",
    ),
    (
        "events",
        &[],
        "Server-sent events: status when something changes, job_ended when a run ends. Needs cfleet serve",
    ),
    (
        "openapi.json",
        &[],
        "The exact description of all this, OpenAPI 3.1",
    ),
];

pub fn time(ms: u64) -> String {
    // Days to a date, after Howard Hinnant's civil_from_days.
    let secs = ms / 1000;
    let z = secs / 86400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let s = secs % 86400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}
fn when(ms: Option<u64>) -> Value {
    ms.map_or(Value::Null, |t| time(t).into())
}
fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.
}

/// What is known about a machine from asking it.
#[derive(Clone, Default)]
pub struct Seen {
    pub connected: bool,
    pub latency_ms: Option<f64>,
    pub vitals: Option<Vitals>,
    pub sampled_at: Option<u64>,
    pub checked_at: Option<u64>,
    pub next_check_at: Option<u64>,
    pub problem: Option<setup::Problem>,
}
pub struct View {
    pub pool: std::sync::Arc<Pool>,
    pub seen: Map<String, Seen>,
    pub warnings: Vec<String>,
}

fn sections(m: &Machine, seen: &Seen) -> serde_json::Map<String, Value> {
    let known = seen.vitals.is_some();
    let v = seen.vitals.clone().unwrap_or_default();
    let mut doc = json!({
        "system":v.system,"cpu":v.cpu,"memory":v.memory,"disk":v.disk,"network":v.network,
        "power":v.power,"thermal":v.thermal,"gpus":v.gpus,"owner":v.owner,
    });
    doc["system"]["os"] = json!(m.os);
    doc["system"]["booted_at"] = when(v.system.booted_at.map(|s| s * 1000));
    if !known {
        for (section, key) in [
            ("system", "architecture"),
            ("system", "cfleet_version"),
            ("cpu", "cores"),
        ] {
            doc[section][key] = Value::Null;
        }
        doc["gpus"] = Value::Null;
    } else if !seen.connected {
        // Old readings would pass for current ones. What it is made of still holds.
        for (section, keep) in [
            (
                "cpu",
                &["model", "cores", "performance_cores", "efficiency_cores"][..],
            ),
            ("memory", &["total_bytes", "swap_total_bytes"]),
            ("disk", &["total_bytes"]),
            ("network", &[]),
            ("power", &[]),
            ("thermal", &[]),
            ("owner", &[]),
        ] {
            for (key, value) in doc[section].as_object_mut().unwrap() {
                if !keep.contains(&key.as_str()) {
                    *value = Value::Null
                }
            }
        }
        for gpu in doc["gpus"].as_array_mut().unwrap() {
            for (key, value) in gpu.as_object_mut().unwrap() {
                if !["name", "cores", "memory_total_bytes"].contains(&key.as_str()) {
                    *value = Value::Null
                }
            }
        }
    }
    let Value::Object(doc) = doc else {
        unreachable!()
    };
    doc
}
fn machine(s: &State, name: &str, m: &Machine, seen: &Seen) -> Value {
    let on: Vec<_> = s
        .jobs
        .iter()
        .filter(|j| j.machine.as_deref() == Some(name))
        .collect();
    let first: Vec<_> = s
        .jobs
        .iter()
        .filter(|j| j.machine.is_none() && s.preferred(j).first().is_some_and(|n| n == name))
        .collect();
    let counted = || on.iter().filter(|j| !j.quick);
    let threads: u32 = counted().map(|j| j.threads).sum();
    let connection = if !m.enabled {
        "disabled"
    } else if seen.connected {
        "connected"
    } else if seen.checked_at.is_some() {
        "offline"
    } else {
        "unknown"
    };
    let problem = seen.problem.as_ref().filter(|_| m.enabled);
    let mine = s.mine.get(name);
    let held = || {
        let policy = limits::Policy {
            limits: m.limits.clone(),
            free: s.free.as_ref().is_some_and(|(n, _)| n == name),
            ..Default::default()
        };
        match policy.decide(&seen.vitals.as_ref()?.reading, false) {
            Decision::Wait(why) => Some((limits::code(why), format!("New jobs wait for {why}"))),
            _ => None,
        }
    };
    // The first that holds. Only these keep every ordinary job off.
    let blocked = if !m.enabled {
        Some(("disabled", "It is disabled in machines.toml".into()))
    } else if let Some(h) = mine {
        Some((
            "reserved",
            format!("Its owner has it until {}", time(h.until)),
        ))
    } else if connection == "offline" {
        Some(("offline", "It doesn't answer".into()))
    } else if connection == "connected" {
        held()
    } else {
        None
    };
    let full = threads >= m.threads
        || counted().count() >= m.limits.max_jobs.unwrap_or(m.slots).max(m.slots) as usize
        || on.iter().any(|j| j.alone);
    let state = match &blocked {
        Some(("disabled" | "reserved" | "offline", _)) => blocked.as_ref().unwrap().0,
        Some(_) => "held",
        None if connection == "unknown" => "unknown",
        None if full => "full",
        None if on.is_empty() => "idle",
        None => "running",
    };
    let mut doc = json!({
        "name":name,
        "label":m.label,
        "description":m.description,
        "state":state,
        "blocked":blocked.map(|(code,detail)|json!({"code":code,"detail":detail})),
        "connection":{
            "state":connection,
            "type":if m.ssh.is_some(){"ssh"}else{"local"},
            "route":seen.vitals.as_ref().filter(|_|seen.connected).and_then(|v|v.route.as_ref()),
            "latency_ms":seen.latency_ms.filter(|_|seen.connected),
            "last_seen_at":when(seen.sampled_at),
            "checked_at":when(seen.checked_at),
            "next_check_at":when(seen.next_check_at.filter(|_|m.enabled)),
            "problem":problem.map(|p|json!({"code":p.check,"detail":p.detail,"fix":p.fix})),
        },
        "queue":{
            "running":on.len(),
            "waiting":first.len(),
            "longest_wait_seconds":first.iter().map(|j|now().saturating_sub(j.queued)/1000).max(),
            "threads":m.threads,
            "threads_used":threads,
            "slots":m.slots,
            "gpu_slots":m.gpu_slots,
            "gpu_slots_used":counted().filter(|j|j.gpu).count(),
            "preferred":s.free.as_ref().is_some_and(|(n,_)|n==name),
            "reserved":mine.map(|h|json!({"until":time(h.until),"stops_jobs_at":when(h.deadline)})),
        },
        "tools":m.has,
        "sampled_at":when(seen.sampled_at.filter(|_|seen.connected)),
        "window_seconds":seen.vitals.as_ref().filter(|_|seen.connected).map(|v|v.window_seconds),
    });
    doc.as_object_mut().unwrap().extend(sections(m, seen));
    doc
}
/// Why a waiting job isn't on a machine that may take it.
fn waits(s: &State, pool: &Pool, j: &Job, name: &str) -> (&'static str, String) {
    let at = now();
    if let Some(h) = s.mine.get(name).filter(|_| s.blocked(j, name)) {
        return (
            "reserved",
            format!("Its owner has it until {}", time(h.until)),
        );
    }
    if let Some(times) = s.dropping(name) {
        return (
            "unstable",
            format!(
                "Its connection dropped {times} times within the hour. Others go first until {}",
                time(s.down[name])
            ),
        );
    }
    if s.down.get(name).is_some_and(|t| *t > at) {
        return ("offline", "It didn't answer a moment ago".into());
    }
    if let Some(t) = j.retry_after.get(name).filter(|t| **t > at) {
        return (
            "held",
            format!("It couldn't take the job, which asks again at {}", time(*t)),
        );
    }
    if !s.preferred(j).iter().any(|n| n == name) {
        return ("not_preferred", "Another machine goes first".into());
    }
    if s.room(pool, name, j).is_some() {
        return ("starting", "It has room".into());
    }
    let on: Vec<_> = s
        .jobs
        .iter()
        .filter(|o| o.id != j.id && !o.quick)
        .filter(|o| o.machine.as_deref() == Some(name) || o.reserved.as_deref() == Some(name))
        .collect();
    if on.iter().any(|o| o.alone) {
        return ("exclusive", "A job has it for itself".into());
    }
    if j.alone && !on.is_empty() {
        return ("exclusive", "The job needs it empty".into());
    }
    if on
        .iter()
        .any(|o| !o.here && !j.here && o.project == j.project && o.lane == j.lane)
    {
        return ("same_lane", "A job of the same lane runs there".into());
    }
    let m = &pool.machine[name];
    if j.gpu && on.iter().filter(|o| o.gpu).count() >= m.gpu_slots as usize {
        return ("graphics", "Its graphics places are taken".into());
    }
    let used: u32 = on.iter().map(|o| o.threads).sum();
    let least = j
        .want
        .min(m.most.unwrap_or(m.threads))
        .min(m.threads)
        .div_ceil(2);
    if on.len() >= m.slots as usize || used + least > m.threads {
        return (
            "full",
            format!(
                "{used} of {} threads are in use by {} jobs",
                m.threads,
                on.len()
            ),
        );
    }
    ("behind", "Jobs ahead of it come first".into())
}
fn job(s: &State, view: &View, j: &Job) -> Value {
    let at = now();
    let usage = j.machine.as_ref().and_then(|n| {
        let seen = view.seen.get(n).filter(|x| x.connected)?;
        seen.vitals
            .as_ref()?
            .jobs
            .get(&format!("{}-{}", j.id, j.attempt))
    });
    let paused = usage.and_then(|u| u.paused_for.as_ref());
    let usual = match &j.machine {
        Some(n) => j.estimates.get(n).and_then(|e| e.usual_ms),
        None => None,
    };
    let known = |n: &&String| view.pool.machine.contains_key(*n);
    let start = j.machine.is_none().then(|| {
        s.preferred(j)
            .iter()
            .filter(known)
            .map(|n| at + history::forecast(s, &view.pool, j, n))
            .min()
    });
    json!({
        "id":j.id,
        "state":if j.machine.is_none(){"waiting"}else if paused.is_some(){"paused"}else{"running"},
        "project":j.project,"lane":j.lane,"label":j.label,"submitted_by":j.who,
        "machine":j.machine,"machines":j.eligible,
        "threads":j.machine.as_ref().map(|_|j.threads),"threads_wanted":j.want,
        "needs":needs(j),"exclusive":j.alone,"priority":j.owner,"attempt":j.starts(),
        "pinned_because":j.why,
        "queued_at":time(j.queued),"started_at":when(j.started.filter(|_|j.machine.is_some())),
        "waited_seconds":seconds(match (&j.machine,j.started){
            (Some(_),Some(t))=>t,_=>at}.saturating_sub(j.queued)),
        "running_seconds":j.started.filter(|_|j.machine.is_some()).map(|t|seconds(at.saturating_sub(t))),
        "usual_seconds":usual.map(seconds),
        "expected_start_at":when(start.flatten()),
        "expected_end_at":when(j.started.zip(usual).map(|(a,b)|a+b).filter(|t|*t>at)),
        "paused_for":paused,
        "used_cores":usage.and_then(|u|u.used_cores),
        "memory_bytes":usage.map(|u|u.memory_bytes),
        "processes":usage.map(|u|u.processes),
        "waiting_for":if j.machine.is_some(){vec![]}else{
            j.eligible.iter().filter(known).map(|n|{
                let (code,detail)=waits(s,&view.pool,j,n);
                json!({"machine":n,"code":code,"detail":detail})
            }).collect()
        },
    })
}
fn needs(j: &Job) -> &'static str {
    if j.cuda {
        "cuda"
    } else if j.gpu {
        "graphics"
    } else {
        "cpu"
    }
}
pub fn status(home: &Path, view: &View) -> Result<Value> {
    let none = Seen::default();
    queue::edit(home, |s| {
        let machines: Vec<_> = view
            .pool
            .machine
            .iter()
            .map(|(n, m)| machine(s, n, m, view.seen.get(n).unwrap_or(&none)))
            .collect();
        let jobs: Vec<_> = s.jobs.iter().map(|j| job(s, view, j)).collect();
        let count =
            |rows: &[Value], f: &dyn Fn(&Value) -> bool| rows.iter().filter(|v| f(v)).count();
        let avoid: Vec<_> = s
            .avoid
            .iter()
            .flat_map(|(p, all)| {
                all.iter().map(move |(n, h)| {
                    json!({"project":p,"machine":n,"until":time(h.until),"why":h.why})
                })
            })
            .collect();
        Ok(json!({
            "at":time(now()),
            "coordinator":view.pool.local,
            "cfleet_version":env!("CARGO_PKG_VERSION"),
            "summary":{
                "machines":machines.len(),
                "connected":count(&machines,&|m|m["connection"]["state"]=="connected"),
                "running":count(&jobs,&|j|j["state"]!="waiting"),
                "waiting":count(&jobs,&|j|j["state"]=="waiting"),
            },
            "machines":machines,
            "jobs":jobs,
            "avoiding":avoid,
            "warnings":view.warnings,
        }))
    })
}
/// One run that ended.
pub fn ended(r: &Record) -> Value {
    let j = &r.job;
    let active = r.run_ms.saturating_sub(r.paused_ms);
    let queued = j.attempt_queued.max(j.queued);
    let ran = r.run_ms > 0;
    json!({
        "id":j.id,"attempt":j.attempt,"project":j.project,"lane":j.lane,"label":j.label,
        "submitted_by":j.who,"machine":j.machine,"needs":needs(j),"threads":j.threads,
        "exclusive":j.alone,"pinned_because":j.why,
        "outcome":r.how,"exit_code":r.code,
        "queued_at":time(queued),"started_at":when(j.started),"ended_at":time(r.ended),
        "waited_seconds":seconds(j.started.unwrap_or(r.ended).saturating_sub(queued)),
        "run_seconds":seconds(r.run_ms),"paused_seconds":seconds(r.paused_ms),
        "send_seconds":seconds(r.send_ms),"fetch_seconds":seconds(r.fetch_ms),
        "sent_bytes":r.sent_bytes,
        "cpu_seconds":ran.then(||seconds(r.cpu_ms)),
        "average_cores":(ran&&active>0).then(||(100*r.cpu_ms/active) as f64/100.),
        // Of its largest process: systems don't keep the sum.
        "largest_process_bytes":Some(r.peak_mb*1048576).filter(|n|*n>0),
    })
}
fn usage(rows: &[Record]) -> Value {
    #[derive(Default)]
    struct Sum {
        runs: u64,
        passed: u64,
        run: u64,
        cpu: u64,
        sent: u64,
        waits: Vec<u64>,
    }
    impl Sum {
        fn add(&mut self, r: &Record) {
            self.runs += 1;
            self.passed += u64::from(r.how == "passed");
            self.run += r.run_ms;
            self.cpu += r.cpu_ms;
            self.sent += r.sent_bytes;
            let queued = r.job.attempt_queued.max(r.job.queued);
            self.waits
                .push(r.job.started.unwrap_or(r.ended).saturating_sub(queued));
        }
        fn doc(mut self, keys: Value) -> Value {
            self.waits.sort_unstable();
            let part = |p: usize| {
                self.waits
                    .get(self.waits.len() * p / 100)
                    .map(|n| seconds(*n))
            };
            let mut doc = json!({
                "runs":self.runs,"passed":self.passed,"run_seconds":seconds(self.run),
                "cpu_seconds":seconds(self.cpu),"sent_bytes":self.sent,
                "median_wait_seconds":part(50),"p90_wait_seconds":part(90),
            });
            let Value::Object(keys) = keys else {
                unreachable!()
            };
            doc.as_object_mut().unwrap().extend(keys);
            doc
        }
    }
    let group = |key: &dyn Fn(&Record) -> Vec<(&'static str, Value)>| -> Vec<Value> {
        let mut all = Map::<String, (Value, Sum)>::new();
        for r in rows {
            let keys: serde_json::Map<_, _> =
                key(r).into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            let keys = Value::Object(keys);
            all.entry(keys.to_string())
                .or_insert_with(|| (keys, Sum::default()))
                .1
                .add(r);
        }
        all.into_values().map(|(k, s)| s.doc(k)).collect()
    };
    let on = |r: &Record| json!(r.job.machine);
    let hour = |r: &Record| json!(time(r.ended / 3_600_000 * 3_600_000));
    json!({
        "by_machine":group(&|r|vec![("machine",on(r))]),
        "by_project":group(&|r|vec![("project",json!(r.job.project)),("machine",on(r))]),
        "by_outcome":group(&|r|vec![("outcome",json!(r.how)),("machine",on(r))]),
        "by_hour":group(&|r|vec![("hour",hour(r)),("machine",on(r))]),
    })
}

/// For Prometheus and whatever reads its format.
fn metrics(status: &Value) -> String {
    use std::fmt::Write;
    const GAUGES: &[(&str, &str, &str)] = &[
        ("cpu_cores", "/cpu/cores", "Logical cores"),
        ("cpu_used_cores", "/cpu/used_cores", "Cores in use"),
        ("load1", "/cpu/load_1m", "Load average over a minute"),
        ("memory_total_bytes", "/memory/total_bytes", "Memory"),
        (
            "memory_available_bytes",
            "/memory/available_bytes",
            "Memory that programs could still get",
        ),
        ("swap_used_bytes", "/memory/swap_used_bytes", "Swap in use"),
        (
            "disk_total_bytes",
            "/disk/total_bytes",
            "Size of the volume with cfleet's files",
        ),
        (
            "disk_available_bytes",
            "/disk/available_bytes",
            "Free space there",
        ),
        (
            "disk_read_bytes_per_second",
            "/disk/read_bytes_per_second",
            "Read from all drives",
        ),
        (
            "disk_written_bytes_per_second",
            "/disk/written_bytes_per_second",
            "Written to all drives",
        ),
        (
            "network_received_bytes_per_second",
            "/network/received_bytes_per_second",
            "Received on the main interface",
        ),
        (
            "network_sent_bytes_per_second",
            "/network/sent_bytes_per_second",
            "Sent on the main interface",
        ),
        (
            "cpu_celsius",
            "/thermal/cpu_celsius",
            "Temperature of the CPU",
        ),
        (
            "battery_percent",
            "/power/battery_percent",
            "Charge of the battery",
        ),
        (
            "connection_latency_ms",
            "/connection/latency_ms",
            "Round trip over the open connection",
        ),
        ("threads", "/queue/threads", "Threads that jobs may use"),
        (
            "threads_used",
            "/queue/threads_used",
            "Threads given to jobs",
        ),
        ("jobs_running", "/queue/running", "Jobs that run"),
        (
            "jobs_waiting",
            "/queue/waiting",
            "Jobs that would go here first",
        ),
        (
            "longest_wait_seconds",
            "/queue/longest_wait_seconds",
            "Wait of the first of them",
        ),
    ];
    let label = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    };
    let rows = status["machines"].as_array().unwrap();
    let mut out = String::new();
    let mut family = |name: &str, help: &str, values: Vec<(String, f64)>| {
        if values.is_empty() {
            return;
        }
        let _ = writeln!(
            out,
            "# HELP cfleet_{name} {help}\n# TYPE cfleet_{name} gauge"
        );
        for (labels, v) in values {
            let _ = writeln!(out, "cfleet_{name}{{{labels}}} {v}");
        }
    };
    let name = |m: &Value| format!("machine=\"{}\"", label(m["name"].as_str().unwrap()));
    let all = |f: &dyn Fn(&Value) -> Option<f64>| -> Vec<_> {
        rows.iter().filter_map(|m| Some((name(m), f(m)?))).collect()
    };
    let yes = |b: bool| f64::from(u8::from(b));
    family(
        "machine_connected",
        "1 if it answers",
        all(&|m| {
            let state = &m["connection"]["state"];
            (state != "unknown" && state != "disabled").then(|| yes(state == "connected"))
        }),
    );
    family(
        "machine_accepts_jobs",
        "0 if it is off, reserved, or held by its limits",
        all(&|m| (m["state"] != "unknown").then(|| yes(m["blocked"].is_null()))),
    );
    family(
        "on_battery",
        "1 if it runs on its battery",
        all(&|m| m["power"]["source"].as_str().map(|s| yes(s == "battery"))),
    );
    for (metric, path, help) in GAUGES {
        family(
            metric,
            help,
            all(&|m| m.pointer(path).and_then(Value::as_f64)),
        );
    }
    for (metric, key, help) in [
        (
            "gpu_used_percent",
            "used_percent",
            "How busy the graphics are",
        ),
        (
            "gpu_memory_used_bytes",
            "memory_used_bytes",
            "Memory in use by the graphics",
        ),
        ("gpu_celsius", "celsius", "Temperature of the graphics"),
    ] {
        let mut values = vec![];
        for m in rows {
            for (i, g) in m["gpus"].as_array().into_iter().flatten().enumerate() {
                if let Some(v) = g[key].as_f64() {
                    values.push((format!("{},gpu=\"{i}\"", name(m)), v))
                }
            }
        }
        family(metric, help, values);
    }
    out
}

pub struct Answer {
    pub code: u16,
    pub kind: &'static str,
    pub body: String,
}
impl Answer {
    pub fn json(code: u16, v: Value) -> Self {
        Self {
            code,
            kind: "application/json",
            body: format!("{v}\n"),
        }
    }
    pub fn error(code: u16, name: &str, message: impl Into<String>) -> Self {
        Self::json(
            code,
            json!({"error":{"code":name,"message":message.into()}}),
        )
    }
}
/// Where the readings come from: a server that keeps them, or one look now.
pub trait Source {
    fn view(&self) -> Result<View>;
    fn samples(&self, since: u64, machine: Option<&str>) -> Option<Value>;
}
fn decode(s: &str) -> Option<String> {
    let mut out = vec![];
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let digit = |b: u8| char::from(b).to_digit(16);
                (digit(bytes.next()?)? * 16 + digit(bytes.next()?)?) as u8
            }
            b'+' => b' ',
            b => b,
        })
    }
    String::from_utf8(out).ok()
}
/// `path`: below /api/v1, or one of the names at the root.
pub fn respond(home: &Path, target: &str, source: &dyn Source) -> Answer {
    route(home, target, source).unwrap_or_else(|e| match e.downcast::<Refused>() {
        Ok(Refused(answer)) => answer,
        Err(e) => Answer::error(503, "unavailable", format!("{e:#}")),
    })
}
struct Refused(Answer);
impl std::fmt::Debug for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.body)
    }
}
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.body)
    }
}
impl std::error::Error for Refused {}
fn refuse<T>(code: u16, name: &str, message: String) -> Result<T> {
    Err(Refused(Answer::error(code, name, message)).into())
}
fn route(home: &Path, target: &str, source: &dyn Source) -> Result<Answer> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.trim_matches('/');
    let path = match path.strip_prefix("api/v1") {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => &rest[1..],
        _ => path,
    };
    let shape = if path.starts_with("machines/") {
        "machines/{name}"
    } else {
        path
    };
    let allowed = PATHS.iter().find(|p| p.0 == shape).map_or(&[][..], |p| p.1);
    let mut given = Map::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(k), Some(v)) = (decode(k), decode(v)) else {
            return refuse(400, "bad_parameter", format!("{pair:?} isn't valid"));
        };
        if !allowed.contains(&k.as_str()) {
            let known = if allowed.is_empty() {
                "It takes none".into()
            } else {
                format!("It takes {}", allowed.join(", "))
            };
            return refuse(
                400,
                "bad_parameter",
                format!("/{path} has no parameter {k:?}. {known}"),
            );
        }
        given.insert(k, v);
    }
    let number = |k: &str, default: f64, most: f64| -> Result<f64> {
        let Some(v) = given.get(k) else {
            return Ok(default);
        };
        match v.parse::<f64>() {
            Ok(n) if n > 0. && n <= most => Ok(n),
            _ => refuse(
                400,
                "bad_parameter",
                format!("{k} is a number above 0, and {most} at most"),
            ),
        }
    };
    let is = |k: &str, v: Option<&str>| given.get(k).is_none_or(|want| Some(want.as_str()) == v);
    // The past knows machines that have gone from the list. Those of now must be on it.
    let listed = |status: &Value, name: &str| -> Result<Value> {
        let rows = status["machines"].as_array().unwrap();
        match rows.iter().find(|m| m["name"] == name) {
            Some(m) => Ok(m.clone()),
            None => {
                let names: Vec<_> = rows.iter().filter_map(|m| m["name"].as_str()).collect();
                refuse(
                    404,
                    "not_found",
                    format!("No machine {name:?}. There are {}", names.join(", ")),
                )
            }
        }
    };
    let past = |default: f64| -> Result<(f64, Vec<Record>)> {
        let hours = number("hours", default, 87600.)?;
        let since = now().saturating_sub((hours * 3_600_000.) as u64);
        let mut rows = queue::read_log(home)?;
        rows.retain(|r| {
            r.ended >= since
                && is("machine", r.job.machine.as_deref())
                && is("project", Some(&r.job.project))
        });
        rows.sort_by_key(|r| std::cmp::Reverse(r.ended));
        Ok((hours, rows))
    };
    Ok(Answer::json(
        200,
        match shape {
            "" => {
                let list: Vec<_> = PATHS
                    .iter()
                    .map(|(p, q, what)| {
                        json!({"path":format!("/api/v1/{p}"),"parameters":q,"about":what})
                    })
                    .collect();
                json!({"name":"cfleet","api":1,"cfleet_version":env!("CARGO_PKG_VERSION"),
                    "endpoints":list,"also":["/metrics","/healthz"]})
            }
            "openapi.json" | "openapi" => {
                return Ok(Answer {
                    code: 200,
                    kind: "application/json",
                    body: OPENAPI.into(),
                });
            }
            "healthz" => json!({"ok":true}),
            "metrics" => {
                return Ok(Answer {
                    code: 200,
                    kind: "text/plain; version=0.0.4; charset=utf-8",
                    body: metrics(&status(home, &source.view()?)?),
                });
            }
            "status" => status(home, &source.view()?)?,
            "machines" => {
                let mut s = status(home, &source.view()?)?;
                json!({"at":s["at"].take(),"machines":s["machines"].take()})
            }
            "machines/{name}" => {
                let name = decode(&path["machines/".len()..]).unwrap_or_default();
                listed(&status(home, &source.view()?)?, &name)?
            }
            "jobs" => {
                if let Some(v) = given.get("state")
                    && !["running", "waiting", "paused"].contains(&v.as_str())
                {
                    return refuse(
                        400,
                        "bad_parameter",
                        "state is running, waiting or paused".into(),
                    );
                }
                let mut s = status(home, &source.view()?)?;
                if let Some(n) = given.get("machine") {
                    listed(&s, n)?;
                }
                let mut jobs = s["jobs"].take();
                jobs.as_array_mut().unwrap().retain(|j| {
                    // A waiting job counts for every machine that may take it.
                    let here = given.get("machine").is_none_or(|n| {
                        j["machine"] == n.as_str()
                            || j["machine"].is_null()
                                && j["machines"].as_array().unwrap().iter().any(|m| m == n)
                    });
                    here && is("project", j["project"].as_str()) && is("state", j["state"].as_str())
                });
                json!({"at":s["at"].take(),"jobs":jobs})
            }
            "history" => {
                let limit = number("limit", 100., 1000.)?.ceil() as usize;
                let (hours, rows) = past(24.)?;
                json!({"at":time(now()),"hours":hours,"total":rows.len(),
                    "runs":rows.iter().take(limit).map(ended).collect::<Vec<_>>()})
            }
            "usage" => {
                let (hours, rows) = past(24.)?;
                let mut doc = usage(&rows);
                doc["at"] = json!(time(now()));
                doc["hours"] = json!(hours);
                doc
            }
            "samples" => {
                let minutes = number("minutes", 60., 1440.)?;
                if let Some(n) = given.get("machine")
                    && !Pool::load(home)?.machine.contains_key(n)
                {
                    return refuse(404, "not_found", format!("No machine {n:?}"));
                }
                let since = now().saturating_sub((minutes * 60_000.) as u64);
                match source.samples(since, given.get("machine").map(String::as_str)) {
                    Some(v) => v,
                    None => {
                        return refuse(
                            409,
                            "needs_server",
                            "Only `cfleet serve` keeps readings. Ask it over HTTP".into(),
                        );
                    }
                }
            }
            "events" => {
                return refuse(
                    409,
                    "needs_server",
                    "Only `cfleet serve` sends events. Ask it over HTTP".into(),
                );
            }
            _ => {
                let known: Vec<_> = PATHS.iter().map(|p| p.0).collect();
                return refuse(
                    404,
                    "not_found",
                    format!("No /{path}. There are {}, metrics", known.join(", ")),
                );
            }
        },
    ))
}

/// One look at every machine, all at once.
struct Now<'a>(&'a Path);
impl Source for Now<'_> {
    fn view(&self) -> Result<View> {
        let pool = Pool::load(self.0)?;
        let seen = thread::scope(|scope| {
            let all: Vec<_> = pool
                .machine
                .iter()
                .filter(|(_, m)| m.enabled)
                .map(|(n, m)| (n, scope.spawn(|| serve::Asker::new(self.0, m).look(m))))
                .collect();
            all.into_iter()
                .map(|(n, t)| (n.clone(), t.join().unwrap()))
                .collect()
        });
        Ok(View {
            pool: pool.into(),
            seen,
            warnings: vec![],
        })
    }
    fn samples(&self, _: u64, _: Option<&str>) -> Option<Value> {
        None
    }
}
/// The document goes to stdout, an error document too. Exit code 1 tells them apart.
pub fn print(home: &Path, target: &str) -> Result<i32> {
    let answer = respond(home, target, &Now(home));
    print!("{}", answer.body);
    Ok(i32::from(answer.code != 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn times_and_encoding() {
        assert_eq!(time(0), "1970-01-01T00:00:00Z");
        assert_eq!(time(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(time(1_798_675_199_999), "2026-12-30T23:59:59Z");
        assert_eq!(decode("a%2Db+c").as_deref(), Some("a-b c"));
        assert_eq!(
            (decode("%2"), decode("%zz"), decode("%ff")),
            (None, None, None)
        );
    }
    #[test]
    fn a_machine_that_left_keeps_its_specs_only() {
        let pool = Pool::parse(&config::inventory()).unwrap();
        let m = &pool.machine["local"];
        let mut seen = Seen {
            connected: true,
            checked_at: Some(1),
            sampled_at: Some(1000),
            vitals: Some(Vitals {
                cpu: vitals::Cpu {
                    model: Some("chip".into()),
                    cores: 8,
                    used_cores: Some(3.),
                    ..Default::default()
                },
                gpus: vec![vitals::Gpu {
                    name: Some("card".into()),
                    used_percent: Some(5.),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let state = State::default();
        let on = machine(&state, "local", m, &seen);
        assert_eq!(on["cpu"]["used_cores"], 3.);
        assert_eq!(on["state"], "idle");
        seen.connected = false;
        let off = machine(&state, "local", m, &seen);
        assert_eq!(
            (&off["state"], &off["blocked"]["code"]),
            (&json!("offline"), &json!("offline"))
        );
        assert_eq!(
            (&off["cpu"]["cores"], &off["cpu"]["used_cores"]),
            (&json!(8), &Value::Null)
        );
        assert_eq!(
            (&off["gpus"][0]["name"], &off["gpus"][0]["used_percent"]),
            (&json!("card"), &Value::Null)
        );
        assert_eq!(off["connection"]["last_seen_at"], "1970-01-01T00:00:01Z");
        let never = machine(&state, "local", m, &Seen::default());
        assert_eq!(
            (&never["state"], &never["cpu"]["cores"]),
            (&json!("unknown"), &Value::Null)
        );
        assert_eq!(never["system"]["os"], env::consts::OS);
    }
    #[test]
    fn a_held_machine_says_what_for() {
        let mut pool = Pool::parse(&config::inventory()).unwrap();
        let m = pool.machine.get_mut("local").unwrap();
        m.limits.min_memory_percent = 10;
        let mut seen = Seen {
            connected: true,
            vitals: Some(Vitals::default()),
            ..Default::default()
        };
        let m = &pool.machine["local"];
        let mut code = |f: &dyn Fn(&mut limits::Reading)| {
            let r = &mut seen.vitals.as_mut().unwrap().reading;
            *r = limits::Reading {
                memory: 50,
                idle: 900,
                ..Default::default()
            };
            f(r);
            let doc = machine(&State::default(), "local", m, &seen);
            (
                doc["state"].as_str().unwrap().to_owned(),
                doc["blocked"]["code"].clone(),
            )
        };
        assert_eq!(code(&|_| ()), ("idle".into(), Value::Null));
        assert_eq!(
            code(&|r| r.battery = true),
            ("held".into(), json!("on_battery"))
        );
        assert_eq!(
            code(&|r| r.memory = 5),
            ("held".into(), json!("low_memory"))
        );
        assert_eq!(
            code(&|r| r.unavailable = true),
            ("held".into(), json!("owner_active"))
        );
    }
}
