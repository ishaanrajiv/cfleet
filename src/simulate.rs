// The queue's own decisions on a made-up clock: whole days of work on machines
// that aren't there, with what the ledger says about their speed and without.
use crate::*;

pub struct Work {
    pub at: u64,
    pub job: Job,
    /// How long it runs on each machine, alone and in a lane that has its files.
    pub takes: Map<String, f64>,
    /// How many cores it keeps busy.
    pub cores: f64,
}
pub struct Done {
    pub job: Job,
    pub wait: u64,
    pub run: u64,
}
pub struct Setup {
    pub pool: Pool,
    /// How many times as long the first run in an empty lane takes.
    pub cold: f64,
    /// What each core that others keep busy adds to the logarithm of a time.
    pub slows: Map<String, f64>,
    pub aware: bool,
}
struct Going {
    id: String,
    on: String,
    /// How long it would still run alone.
    left: f64,
    cores: f64,
    /// What others kept busy so far, in core-milliseconds.
    beside: f64,
}
struct Clock;
impl Clock {
    fn set(&self, at: u64) {
        CLOCK.set(Some(at))
    }
}
impl Drop for Clock {
    fn drop(&mut self) {
        CLOCK.set(None)
    }
}
impl Setup {
    fn slows(&self, name: &str) -> f64 {
        self.slows.get(name).copied().unwrap_or(0.)
    }
    pub fn run(&self, work: &[Work]) -> Vec<Done> {
        let clock = Clock;
        let mut state = State::default();
        let mut log: Vec<Record> = vec![];
        let mut warm = std::collections::BTreeSet::new();
        let mut going: Vec<Going> = vec![];
        let mut done = vec![];
        let mut next = 0;
        let mut at = 0;
        while next < work.len() || !state.jobs.is_empty() {
            let last = at;
            // For each that runs: how much slower it goes, and beside what.
            let pace: Vec<_> = going
                .iter()
                .map(|g| {
                    let there = going.iter().filter(|o| o.on == g.on);
                    let others = there.map(|o| o.cores).sum::<f64>() - g.cores;
                    ((self.slows(&g.on) * others).exp(), others)
                })
                .collect();
            let end = going.iter().zip(&pace);
            let end = end.map(|(g, p)| last + (g.left * p.0).ceil() as u64).min();
            let arrives = work.get(next).map(|w| w.at);
            at = match (end, arrives) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => a.or(b).expect("a job that can start nowhere"),
            };
            clock.set(at);
            for (g, (slower, others)) in going.iter_mut().zip(pace) {
                let spent = (at - last) as f64;
                g.left -= spent / slower;
                g.beside += spent * others;
            }
            while let Some(i) = going.iter().position(|g| g.left < 1e-3) {
                let ended = going.remove(i);
                let i = state.jobs.iter().position(|j| j.id == ended.id).unwrap();
                let job = state.jobs[i].clone();
                state.vacate(i);
                state.jobs.remove(i);
                let run = (at - job.started.unwrap()).max(1);
                done.push(Done {
                    wait: job.started.unwrap() - job.queued,
                    run,
                    job: job.clone(),
                });
                log.push(Record {
                    job,
                    ended: at,
                    how: "passed".into(),
                    code: 0,
                    send_ms: 0,
                    sent_bytes: 0,
                    fetch_ms: 0,
                    run_ms: run,
                    peak_mb: 500,
                    paused_ms: 0,
                    cpu_ms: (run as f64 * ended.cores) as u64,
                    simulators: Some(0),
                    others: Some(ended.beside / run as f64),
                    reading: None,
                });
            }
            while work.get(next).is_some_and(|w| w.at <= at) {
                let mut j = Job {
                    id: format!("{next:06}"),
                    queued: at,
                    files: "sent".into(),
                    ..work[next].job.clone()
                };
                for name in &j.eligible {
                    let e = history::estimate(&log, &j, name);
                    j.estimates.insert(name.clone(), e);
                }
                if self.aware {
                    speed::inform(&log, &state.jobs, &self.pool, &mut j);
                }
                j.recent = history::built(&log, &j, history::MEMORY);
                j.eligible.sort_by_key(|n| self.pool.machine[n].order);
                state.jobs.push(j);
                next += 1;
            }
            while let Some(j) = (0..state.jobs.len())
                .filter(|i| state.jobs[*i].machine.is_none())
                .collect::<Vec<_>>()
                .into_iter()
                .find_map(|i| state.admit(&self.pool, i))
            {
                let name = j.machine.clone().unwrap();
                let w = &work[j.id.parse::<usize>().unwrap()];
                let fresh = warm.insert((j.project.clone(), j.lane.clone(), name.clone()));
                going.push(Going {
                    id: j.id,
                    left: w.takes[&name] * if fresh { self.cold } else { 1. },
                    on: name,
                    cores: w.cores,
                    beside: 0.,
                });
            }
        }
        done
    }
}
/// The mean time from asking to having the results, in seconds.
pub fn turnaround<'a>(done: impl IntoIterator<Item = &'a Done>) -> f64 {
    let (mut sum, mut n) = (0, 0);
    for d in done {
        sum += d.wait + d.run;
        n += 1;
    }
    sum as f64 / 1000. / f64::from(n.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use env::consts::OS;

    const START: u64 = 1_800_000_000_000;
    /// The same numbers every time, from 0 to 1.
    struct Dice(u64);
    impl Dice {
        fn roll(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as f64 / (1u64 << 31) as f64
        }
        /// Around 1, mostly between 0.7 and 1.4.
        fn noise(&mut self) -> f64 {
            ((self.roll() + self.roll() + self.roll() - 1.5) * 0.7).exp()
        }
    }
    fn pool(machines: &[(&str, &str)]) -> Pool {
        let mut text = format!("local='{}'\n", machines[0].0);
        for (name, more) in machines {
            text += &format!("[machine.{name}]\nos='{OS}'\nthreads=8\nslots=2\n{more}\n");
            if *name != machines[0].0 {
                text += &format!("ssh='{name}'\n");
            }
        }
        Pool::parse(&text).unwrap()
    }
    type Takes<'a> = &'a dyn Fn(&str, &str, u64) -> f64;
    /// Jobs of the kinds in turn, one every so many seconds. `takes` is how
    /// long a job of 100 takes by kind, machine and time.
    fn jobs(
        pool: &Pool,
        n: usize,
        every: f64,
        kinds: &[(&str, &[&str])],
        takes: Takes,
    ) -> Vec<Work> {
        let mut dice = Dice(7);
        let mut at = START as f64;
        let all: Vec<_> = pool.machine.keys().map(String::as_str).collect();
        (0..n)
            .map(|i| {
                at += every * 2000. * dice.roll();
                let (kind, on) = kinds[i % kinds.len()];
                let size = 0.4 + 1.2 * dice.roll();
                let on = if on.is_empty() { &all } else { on };
                Work {
                    at: at as u64,
                    cores: 3.,
                    job: Job {
                        project: "p".into(),
                        lane: format!("{kind}-{}", (dice.roll() * 6.) as u64),
                        kind: kind.into(),
                        family: format!("{kind} {}", (dice.roll() * 12.) as u64),
                        eligible: on.iter().map(|s| (*s).into()).collect(),
                        want: 4,
                        ..Default::default()
                    },
                    takes: on
                        .iter()
                        .map(|m| {
                            let t = takes(kind, m, at as u64 - START);
                            ((*m).into(), t * 1000. * size * dice.noise())
                        })
                        .collect(),
                }
            })
            .collect()
    }
    /// What it takes without and with the ledger's word on speed.
    fn both(pool: Pool, work: &[Work]) -> [Vec<Done>; 2] {
        let slows = pool.machine.keys().map(|n| (n.clone(), 0.06));
        let mut setup = Setup {
            slows: slows.collect(),
            pool,
            cold: 1.3,
            aware: false,
        };
        let usual = setup.run(work);
        setup.aware = true;
        [usual, setup.run(work)]
    }
    fn share(done: &[Done], kind: &str, machine: &str) -> f64 {
        let of: Vec<_> = done.iter().filter(|d| d.job.kind == kind).collect();
        let on = of
            .iter()
            .filter(|d| d.job.machine.as_deref() == Some(machine));
        on.count() as f64 / of.len() as f64
    }
    fn report(what: &str, [a, b]: &[Vec<Done>; 2]) -> (f64, f64) {
        let (x, y) = (turnaround(a), turnaround(b));
        println!(
            "{what:44} {x:7.0}s -> {y:7.0}s  {:+.0}%",
            (y / x - 1.) * 100.
        );
        (x, y)
    }

    #[test]
    fn equal_machines_lose_nothing() {
        for every in [40., 60., 120.] {
            let p = pool(&[("a", ""), ("b", "")]);
            let w = jobs(&p, 500, every, &[("x", &[]), ("y", &[])], &|_, _, _| 100.);
            let (usual, aware) =
                report(&format!("two alike, one job every {every}s"), &both(p, &w));
            assert!(aware < usual * 1.05, "{usual} {aware}");
        }
    }
    #[test]
    fn a_fast_machine_gets_the_work() {
        for (every, more) in [(40., 1.03), (80., 0.9), (160., 0.8)] {
            let p = pool(&[("a", ""), ("fast", "")]);
            let w = jobs(&p, 500, every, &[("x", &[])], &|_, m, _| {
                if m == "fast" { 50. } else { 150. }
            });
            let (usual, aware) = report(
                &format!("one 3x as fast, one job every {every}s"),
                &both(p, &w),
            );
            assert!(aware < usual * more, "{usual} {aware}");
        }
    }
    #[test]
    fn each_kind_finds_its_machine() {
        let p = pool(&[("a", ""), ("b", "")]);
        let w = jobs(&p, 500, 60., &[("x", &[]), ("y", &[])], &|k, m, _| {
            if (k == "x") == (m == "a") { 50. } else { 150. }
        });
        let done = both(p, &w);
        let (usual, aware) = report("each fast at one kind", &done);
        assert!(aware < usual * 0.8, "{usual} {aware}");
        assert!(share(&done[1], "x", "a") > 0.75 && share(&done[1], "y", "b") > 0.75);
    }
    #[test]
    fn a_wrong_order_is_only_a_start() {
        let p = pool(&[("slow", "order=-1"), ("fast", "order=1")]);
        let w = jobs(&p, 500, 60., &[("x", &[])], &|_, m, _| {
            if m == "fast" { 50. } else { 150. }
        });
        let (usual, aware) = report("the slow one has the lower order", &both(p, &w));
        assert!(aware < usual * 0.8, "{usual} {aware}");
    }
    #[test]
    fn work_that_fits_one_machine_keeps_its_place() {
        for every in [25., 30., 40.] {
            let p = pool(&[("a", ""), ("b", ""), ("only", "")]);
            let w = jobs(
                &p,
                600,
                every,
                &[("any", &[]), ("any", &[]), ("gpu", &["only"])],
                &|k, m, _| {
                    if k == "gpu" || m == "only" { 60. } else { 100. }
                },
            );
            let done = both(p, &w);
            report(&format!("one machine has the card, every {every}s"), &done);
            let of = |d: &[Done]| turnaround(d.iter().filter(|d| d.job.kind == "gpu"));
            println!(
                "{:44} {:7.0}s -> {:7.0}s",
                "  its own work",
                of(&done[0]),
                of(&done[1])
            );
            assert!(of(&done[1]) < of(&done[0]) * 1.15);
            assert!(turnaround(&done[1]) < turnaround(&done[0]) * 1.03);
        }
    }
    #[test]
    fn a_new_machine_gets_its_share() {
        let p = pool(&[("a", ""), ("b", ""), ("new", "")]);
        let mut w = jobs(&p, 600, 50., &[("x", &[])], &|_, m, _| {
            if m == "new" { 40. } else { 120. }
        });
        for w in &mut w[..300] {
            w.job.eligible.retain(|n| n != "new")
        }
        let done = both(p, &w).map(|v| {
            v.into_iter()
                .filter(|d| d.job.id.as_str() >= "000300")
                .collect::<Vec<_>>()
        });
        let (usual, aware) = report("a fast one is added", &done);
        assert!(
            aware < usual * 0.95 && share(&done[1], "x", "new") > 0.5,
            "{usual} {aware}"
        );
    }
    #[test]
    fn one_that_slows_down_is_found_out() {
        let p = pool(&[("a", ""), ("b", "")]);
        let day = 86_400_000;
        let w = jobs(&p, 1200, 240., &[("x", &[])], &|_, m, at| match m {
            "a" => 100.,
            _ if at < day => 50.,
            _ => 300.,
        });
        let done = both(p, &w);
        report("one turns from 2x as fast to 3x as slow", &done);
        let late = |d: &&Done| d.job.queued > START + day * 3 / 2;
        let [usual, aware] = [0, 1].map(|i| turnaround(done[i].iter().filter(late)));
        println!("{:44} {usual:7.0}s -> {aware:7.0}s", "  half a day later");
        assert!(aware < usual * 0.9, "{usual} {aware}");
    }
}
