// How fast each machine is for each kind of work, learned from the ledger.
//
// A run's time is taken apart as command + machine + empty lane + load, on a
// logarithmic scale, so that machines are compared only through commands that
// ran on several of them, and a run beside many others says no more against a
// machine than it should. Every effect starts at none and is believed as
// matching runs add up. Old runs fade, so a machine that changed is measured
// again.
use crate::*;
use history::MEMORY;

/// Matching commands it takes to believe half of a difference.
const DOUBT: f64 = 2.;
/// The same for what load does, in squared shares of a machine's threads.
const LOAD_DOUBT: f64 = 0.5;
/// Times the effects are worked out anew from each other.
const ROUNDS: usize = 20;
/// Runs count half after this long.
const FADE: f64 = 3. * 86_400_000.;
/// The newest runs of a command on a machine that say how long it takes there.
const NEWEST: usize = 5;
/// Another machine must finish this much sooner to go before the usual order.
pub const CLEAR: f64 = 1.25;
pub const WORTH_MS: f64 = 5_000.;
/// Runs of a kind a machine gets before it counts as tried.
const TRIED: usize = 3;

type Command<'a> = (&'a str, &'a str);
type Effects = Map<String, f64>;
type Cells<'a> = Map<&'a str, Cell>;
#[derive(Clone, Copy)]
struct Cell {
    /// The logarithm of its usual time, alone and in a lane that has its files.
    time: f64,
    weight: f64,
}
struct Run<'a> {
    of: &'a Record,
    machine: &'a str,
    command: Command<'a>,
    kind: String,
    time: f64,
    weight: f64,
    cold: bool,
    /// The share of the machine that others kept busy meanwhile.
    load: f64,
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Basis {
    /// This command ran there.
    Measured,
    /// It ran elsewhere.
    Scaled,
    /// Only similar work ran.
    Rough,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Expect {
    /// How long it runs beside no other job.
    pub run_ms: u64,
    /// Sending its files and fetching the results.
    pub travel_ms: u64,
    /// What each core that other jobs keep busy adds to the logarithm.
    pub slows: f64,
    pub basis: Basis,
}
impl Expect {
    /// From its turn to its results, beside jobs that keep these cores busy.
    pub fn ms(&self, busy: f64) -> f64 {
        self.run_ms as f64 * (self.slows * busy).exp() + self.travel_ms as f64
    }
}
/// What the jobs in the ledger kept busy on one machine, over time.
#[derive(Default)]
struct Busy {
    /// Since when, how many cores, and the core-milliseconds until then.
    steps: Vec<(u64, f64, f64)>,
}
impl Busy {
    fn new(mut changes: Vec<(u64, f64)>) -> Self {
        changes.sort_by_key(|c| c.0);
        let (mut cores, mut sum, mut last) = (0., 0., 0);
        let steps = changes.into_iter().map(|(at, change)| {
            sum += cores * (at - last) as f64;
            cores += change;
            last = at;
            (at, cores, sum)
        });
        Self {
            steps: steps.collect(),
        }
    }
    fn until(&self, at: u64) -> f64 {
        match self.steps.partition_point(|s| s.0 <= at) {
            0 => 0.,
            i => {
                let (since, cores, sum) = self.steps[i - 1];
                sum + cores * (at - since) as f64
            }
        }
    }
}
pub struct Speeds<'a> {
    runs: Vec<Run<'a>>,
    cells: Map<Command<'a>, Cells<'a>>,
    overall: Effects,
    kinds: Map<String, Effects>,
    /// What an empty lane adds, by project.
    cold: Map<&'a str, f64>,
    warm: std::collections::BTreeSet<(&'a str, &'a str, &'a str)>,
    /// What a machine adds if others keep all its threads busy.
    slows: Effects,
    threads: Map<String, f64>,
    /// The share lately kept busy by what isn't a job.
    outside: Effects,
}
/// A script of a project's own is not that of another with the same name.
fn kind(j: &Job) -> String {
    if j.kind.contains('/') {
        format!("{}:{}", j.project, j.kind)
    } else {
        j.kind.clone()
    }
}
fn command(j: &Job) -> Command<'_> {
    let name = if j.family.is_empty() {
        &j.fingerprint
    } else {
        &j.family
    };
    (&j.project, name)
}
fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (n > 0).then(|| (v[n / 2] + v[(n - 1) / 2]) / 2.)
}
fn of(effects: &Effects, name: &str) -> f64 {
    effects.get(name).copied().unwrap_or(0.)
}
/// When the command itself ran.
fn span(r: &Record) -> (u64, u64) {
    let end = r.ended.saturating_sub(r.fetch_ms);
    (end.saturating_sub(r.run_ms), end)
}
/// The machines' effects that explain these commands best, drawn to what was
/// known before. Runs that are far off count less.
fn fit(commands: &[&Cells], before: &Effects) -> Effects {
    let names: Vec<&String> = before.keys().collect();
    let start: Vec<f64> = before.values().copied().collect();
    let index = |name: &str| names.binary_search_by(|n| n.as_str().cmp(name)).unwrap();
    let commands: Vec<Vec<(usize, Cell)>> = commands
        .iter()
        .filter(|c| c.len() > 1)
        .map(|c| c.iter().map(|(n, cell)| (index(n), *cell)).collect())
        .collect();
    let mut found = start.clone();
    for _ in 0..ROUNDS {
        let mut sums = vec![(0., 0.); names.len()];
        for cells in &commands {
            let base = median(cells.iter().map(|(i, c)| c.time - found[*i]).collect()).unwrap();
            for (i, cell) in cells {
                let off = cell.time - base;
                let weight = cell.weight.min(2.) / 1f64.max((off - found[*i]).abs() / 0.5);
                sums[*i].0 += weight * off;
                sums[*i].1 += weight;
            }
        }
        for (i, (sum, weight)) in sums.into_iter().enumerate() {
            found[i] = (sum + DOUBT * start[i]) / (weight + DOUBT)
        }
    }
    before.keys().cloned().zip(found).collect()
}
/// What load does to the same command on the same machine. What is seen on
/// every machine is where each starts.
fn slowdown(runs: &[Run], pool: &Pool) -> Effects {
    let mut same: Map<(Command, &str), Vec<&Run>> = Map::new();
    for r in runs {
        same.entry((r.command, r.machine)).or_default().push(r);
    }
    let mut sums: Map<&str, (f64, f64)> = Map::new();
    for ((_, name), v) in &same {
        let n = v.len() as f64;
        let load = v.iter().map(|r| r.load).sum::<f64>() / n;
        let time = median(v.iter().map(|r| r.time).collect()).unwrap();
        let sum = sums.entry(name).or_default();
        for r in v {
            let (x, y) = (r.load - load, (r.time - time).clamp(-1., 1.));
            sum.0 += r.weight * x * y;
            sum.1 += r.weight * x * x;
        }
    }
    let (xy, xx) = sums.values().fold((0., 0.), |a, b| (a.0 + b.0, a.1 + b.1));
    let all = xy / (xx + LOAD_DOUBT);
    let each = pool.machine.keys().map(|name| {
        let (xy, xx) = sums.get(name.as_str()).copied().unwrap_or_default();
        let found = (xy + LOAD_DOUBT * all) / (xx + LOAD_DOUBT);
        (name.clone(), found.clamp(0., 2.))
    });
    each.collect()
}
impl<'a> Speeds<'a> {
    pub fn learn(log: &'a [Record], pool: &Pool) -> Self {
        let at = now();
        let threads: Map<_, _> = pool
            .machine
            .iter()
            .map(|(n, m)| (n.clone(), f64::from(m.threads.max(1))))
            .collect();
        let recent: Vec<_> = log
            .iter()
            .filter(|r| at.saturating_sub(r.ended) < MEMORY && !r.job.quick && r.run_ms > 0)
            .filter_map(|r| Some((r, r.job.machine.as_deref()?)))
            .filter(|(_, machine)| threads.contains_key(*machine))
            .collect();
        let mut changes: Map<&str, Vec<(u64, f64)>> = Map::new();
        let cores = |r: &Record| r.cpu_ms as f64 / r.run_ms as f64;
        for (r, machine) in &recent {
            let (start, end) = span(r);
            let of = changes.entry(machine).or_default();
            of.extend([(start, cores(r)), (end, -cores(r))]);
        }
        let busy: Map<_, _> = changes
            .into_iter()
            .map(|(n, v)| (n, Busy::new(v)))
            .collect();
        let mut warm = std::collections::BTreeSet::new();
        let mut runs = vec![];
        let mut beside: Map<&str, Vec<f64>> = Map::new();
        for (r, machine) in recent {
            let lane = (r.job.project.as_str(), r.job.lane.as_str(), machine);
            let sent = !r.job.here && !r.job.files.is_empty();
            let cold = sent && !warm.contains(&lane);
            if sent && history::leaves_files(r) {
                warm.insert(lane);
            }
            let (start, end) = span(r);
            let jobs = (busy[machine].until(end) - busy[machine].until(start)) / r.run_ms as f64;
            let jobs = (jobs - cores(r)).max(0.);
            let threads = threads[machine];
            let others = r.others.unwrap_or(jobs);
            if r.others.is_some() && at.saturating_sub(r.ended) < 3_600_000 {
                beside
                    .entry(machine)
                    .or_default()
                    .push((others - jobs).max(0.) / threads)
            }
            if r.how == "passed" {
                runs.push(Run {
                    of: r,
                    machine,
                    command: command(&r.job),
                    kind: kind(&r.job),
                    time: (r.run_ms.saturating_sub(r.paused_ms).max(100) as f64).ln(),
                    weight: 0.5f64.powf(at.saturating_sub(r.ended) as f64 / FADE),
                    cold,
                    load: (others / threads).min(2.),
                })
            }
        }
        let mut pairs: Map<(Command, &str), [Vec<f64>; 2]> = Map::new();
        for r in &runs {
            pairs.entry((r.command, r.machine)).or_default()[usize::from(r.cold)].push(r.time);
        }
        let mut extra: Map<&str, Vec<f64>> = Map::new();
        for ((command, _), [warm, cold]) in pairs {
            if let (Some(warm), Some(cold)) = (median(warm), median(cold)) {
                extra
                    .entry(command.0)
                    .or_default()
                    .push((cold - warm).max(0.))
            }
        }
        let cold: Map<_, _> = extra
            .into_iter()
            .map(|(project, v)| {
                let n = v.len() as f64;
                (project, median(v).unwrap() * n / (n + DOUBT))
            })
            .collect();
        for r in runs.iter_mut().filter(|r| r.cold) {
            r.time -= cold.get(r.command.0).unwrap_or(&0.)
        }
        let slows = slowdown(&runs, pool);
        for r in &mut runs {
            r.time -= slows[r.machine] * r.load
        }
        let mut newest: Map<Command, Map<&str, Vec<&Run>>> = Map::new();
        let mut names: Map<Command, &str> = Map::new();
        for r in runs.iter().rev() {
            let by = newest.entry(r.command).or_default();
            let v = by.entry(r.machine).or_default();
            if v.len() < NEWEST {
                v.push(r)
            }
            if !r.kind.is_empty() {
                names.entry(r.command).or_insert(&r.kind);
            }
        }
        let cells: Map<Command, Cells> = newest
            .into_iter()
            .map(|(command, by)| {
                let by = by.into_iter().map(|(name, v)| {
                    let cell = Cell {
                        time: median(v.iter().map(|r| r.time).collect()).unwrap(),
                        weight: v.iter().map(|r| r.weight).sum(),
                    };
                    (name, cell)
                });
                (command, by.collect())
            })
            .collect();
        let said: Effects = pool
            .machine
            .iter()
            .map(|(n, m)| (n.clone(), -m.speed.ln()))
            .collect();
        let overall = fit(&cells.values().collect::<Vec<_>>(), &said);
        let mut groups: Map<&str, Vec<&Cells>> = Map::new();
        for (command, kind) in names {
            groups.entry(kind).or_default().push(&cells[&command]);
        }
        // One without a command that ran on two machines says nothing new.
        let tells = |v: &Vec<&Cells>| v.iter().any(|c| c.len() > 1);
        let kinds = groups
            .into_iter()
            .filter(|(_, v)| tells(v))
            .map(|(kind, v)| (kind.to_owned(), fit(&v, &overall)))
            .collect();
        let outside = beside
            .into_iter()
            .map(|(n, mut v)| (n.to_owned(), median(v.split_off(v.len().saturating_sub(5)))))
            .filter_map(|(n, v)| Some((n, v?)))
            .collect();
        Self {
            runs,
            cells,
            overall,
            kinds,
            cold,
            warm,
            slows,
            threads,
            outside,
        }
    }
    fn effects(&self, kind: &str) -> &Effects {
        self.kinds.get(kind).unwrap_or(&self.overall)
    }
    /// The logarithm of a run's time, alone and in a lane that has its files.
    fn time(&self, j: &Job, name: &str) -> Option<(f64, Basis)> {
        let effects = self.effects(&kind(j));
        let here = of(effects, name);
        if let Some(cells) = self.cells.get(&command(j)) {
            let others = cells.iter().filter(|(n, _)| **n != name);
            let (sum, weight) = others.fold((0., 0.), |(sum, weight), (n, c)| {
                let time = c.time - of(effects, n) + here;
                (sum + c.weight * time, weight + c.weight)
            });
            // What it took there counts like its runs, all others like one.
            let own = cells.get(name);
            let (time, runs) = own.map_or((0., 0.), |c| (c.time, c.weight.max(1e-3)));
            let elsewhere = weight.min(1.);
            let scaled = if weight > 0. { sum / weight } else { 0. };
            let basis = if runs > 0. {
                Basis::Measured
            } else {
                Basis::Scaled
            };
            let time = (time * runs + scaled * elsewhere) / (runs + elsewhere);
            return Some((time, basis));
        }
        let like = |f: &dyn Fn(&Run) -> bool| {
            let v = self.runs.iter().rev().filter(|r| f(r)).take(20);
            median(
                v.map(|r| r.time - of(self.effects(&r.kind), r.machine))
                    .collect(),
            )
        };
        let asked = kind(j);
        let same = |r: &Run| r.of.job.project == j.project && r.of.job.gpu == j.gpu;
        let base = like(&|r| same(r) && r.of.job.lane == j.lane)
            .or_else(|| like(&|r| same(r) && !asked.is_empty() && r.kind == asked))
            .or_else(|| like(&same))?;
        Some((base + here, Basis::Rough))
    }
    /// How long its files and results took on their way there.
    fn travel(&self, j: &Job, name: &str, cold: bool) -> u64 {
        let usual = |f: &dyn Fn(&Run) -> bool| {
            let v = self.runs.iter().rev().filter(|r| {
                r.machine == name && r.cold == cold && !r.of.job.files.is_empty() && f(r)
            });
            let times = v.take(10).map(|r| (r.of.send_ms + r.of.fetch_ms) as f64);
            median(times.collect())
        };
        usual(&|r| r.of.job.project == j.project)
            .or_else(|| usual(&|_| true))
            .unwrap_or(0.) as u64
    }
    pub fn expect(&self, j: &Job, name: &str) -> Option<Expect> {
        let (mut time, basis) = self.time(j, name)?;
        let cold = !self.warm.contains(&(&*j.project, &*j.lane, name));
        if cold {
            time += self.cold.get(&*j.project).unwrap_or(&0.)
        }
        let slows = of(&self.slows, name);
        time += slows * of(&self.outside, name);
        Some(Expect {
            run_ms: time.exp().min(1e12) as u64,
            travel_ms: self.travel(j, name, cold),
            slows: slows / self.threads.get(name)?,
            basis,
        })
    }
    /// How often such work ran there, up to where it counts as tried.
    pub fn tried(&self, j: &Job, name: &str) -> usize {
        let kind = kind(j);
        if kind.is_empty() {
            return TRIED;
        }
        let runs = self.runs.iter().rev();
        runs.filter(|r| r.machine == name && r.kind == kind)
            .take(TRIED)
            .count()
    }
}
/// Fills in what a job's choice of machine rests on.
pub fn inform(log: &[Record], pool: &Pool, j: &mut Job) {
    if !pool.by_speed || j.quick || j.eligible.len() < 2 {
        return;
    }
    let speeds = Speeds::learn(log, pool);
    for name in j.eligible.clone() {
        let expect = speeds.expect(j, &name);
        let tried = speeds.tried(j, &name);
        let e = j.estimates.entry(name).or_default();
        e.expect = expect;
        e.tried = tried;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use env::consts::OS;

    fn pool(more: &str) -> Pool {
        let text = format!(
            "local='a'\n[machine.a]\nos='{OS}'\nthreads=8\n\
             [machine.b]\nos='{OS}'\nssh='b'\nthreads=8\n{more}"
        );
        Pool::parse(&text).unwrap()
    }
    /// A run of 100 s by nature, in a lane that has its files.
    fn ran(command: &str, kind: &str, machine: &str, times: f64, others: f64) -> Record {
        Record {
            job: Job {
                project: "p".into(),
                lane: "l".into(),
                family: command.into(),
                kind: kind.into(),
                machine: Some(machine.into()),
                eligible: vec!["a".into(), "b".into()],
                ..Default::default()
            },
            ended: now(),
            how: "passed".into(),
            code: 0,
            send_ms: 0,
            sent_bytes: 0,
            fetch_ms: 0,
            run_ms: (times * 100_000.) as u64,
            peak_mb: 0,
            paused_ms: 0,
            cpu_ms: 0,
            simulators: None,
            others: Some(others),
            reading: None,
        }
    }
    /// How many times as long it is expected to take on `a` as on `b`.
    fn ratio(log: &[Record], pool: &Pool, command: &str, kind: &str) -> f64 {
        let speeds = Speeds::learn(log, pool);
        let j = ran(command, kind, "a", 1., 0.).job;
        let ms = |n| speeds.expect(&j, n).unwrap().ms(0.);
        ms("a") / ms("b")
    }
    #[test]
    fn differences_are_believed_as_runs_add_up() {
        let both = |n: usize| -> Vec<_> {
            let of = |i| format!("x {i}");
            let runs =
                (0..n).flat_map(|i| [ran(&of(i), "x", "a", 3., 0.), ran(&of(i), "x", "b", 1., 0.)]);
            runs.collect()
        };
        let p = pool("");
        let [one, few, many] = [1, 4, 40].map(|n| ratio(&both(n), &p, "new", "x"));
        assert!(1.1 < one && one < few && few < many, "{one} {few} {many}");
        assert!((2.6..3.1).contains(&many), "{many}");
        // Another kind is taken to be like the rest at first.
        assert!(ratio(&both(40), &p, "new", "y") > 2.);
    }
    #[test]
    fn a_busy_machine_does_not_count_as_a_slow_one() {
        // Alike, but `a` is mostly full when it is measured. Six busy cores
        // make any job take 1.8 times as long.
        let slow = |others: f64| (others * 0.1).exp();
        let mut log = vec![];
        for i in 0..30 {
            let command = format!("x {i}");
            for (machine, loads) in [("a", [6., 7., 1.]), ("b", [0., 1., 5.])] {
                for others in loads {
                    let mut r = ran(&command, "x", machine, slow(others), others);
                    r.ended -= 2 * 3_600_000;
                    log.push(r);
                }
            }
        }
        let p = pool("");
        let seen = ratio(&log, &p, "new", "x");
        assert!((0.9..1.15).contains(&seen), "{seen}");
        // What is running there now counts again.
        let e = Speeds::learn(&log, &p).expect(&log[0].job, "a").unwrap();
        let more = e.ms(6.) / e.ms(0.);
        assert!((1.5..2.).contains(&more), "{more}");
        // So does what isn't a job, if it was there within the hour.
        let mut lately = log.clone();
        for r in &mut lately {
            r.ended += 2 * 3_600_000 - 1000;
        }
        assert!(ratio(&lately, &p, "new", "x") > 1.3);
        // Without a word on load, `a` looks slow.
        for r in &mut log {
            r.others = Some(0.);
        }
        assert!(ratio(&log, &p, "new", "x") > 1.3);
    }
    #[test]
    fn load_is_known_from_the_ledger_alone() {
        // Two at once on `a`, as an older version recorded them.
        let run = |id: u64| {
            let mut r = ran("x", "x", "a", 1., 0.);
            r.job.id = id.to_string();
            r.others = None;
            r.cpu_ms = 400_000;
            r
        };
        let log = [run(1), run(2)];
        let speeds = Speeds::learn(&log, &pool(""));
        assert!(speeds.runs.iter().all(|r| (r.load - 0.5).abs() < 0.01));
    }
    #[test]
    fn a_speed_said_by_hand_is_where_it_starts() {
        let log = [ran("x", "x", "a", 1., 0.)];
        let said = ratio(&log, &pool("speed=3\n"), "new", "x");
        assert!((said - 3.).abs() < 0.01, "{said}");
    }
    #[test]
    fn an_empty_lane_takes_longer() {
        let mut log = vec![];
        for lane in 0..8 {
            for times in [2., 1., 1.] {
                let mut r = ran(&format!("x {lane}"), "x", "a", times, 0.);
                r.job.lane = format!("l{lane}");
                r.job.files = "sent".into();
                log.push(r);
            }
        }
        let p = pool("");
        let speeds = Speeds::learn(&log, &p);
        let mut j = log[0].job.clone();
        let warm = speeds.expect(&j, "a").unwrap().run_ms as f64;
        j.lane = "new".into();
        let cold = speeds.expect(&j, "a").unwrap().run_ms as f64;
        assert!((1.5..2.1).contains(&(cold / warm)), "{cold} {warm}");
    }
}
