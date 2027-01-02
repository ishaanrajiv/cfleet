use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap as Map,
    env, fs,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// The standard ones panic when nobody reads the output any more, as after
// `cfleet run ... 2>&1 | head -1`, and that would take the job along.
macro_rules! print {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($t)*);
    }};
}
macro_rules! println {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
macro_rules! eprintln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

mod api;
mod capacity;
mod classify;
mod config;
mod files;
mod handoff;
mod history;
mod install;
mod lifetime;
mod limits;
mod process;
mod queue;
mod report;
mod run;
mod serve;
mod setup;
#[cfg(test)]
mod simulate;
mod speed;
mod store;
mod tail;
mod ticket;
mod transfer;
mod vitals;
mod worker;
use config::*;
use queue::*;

#[derive(Parser)]
#[command(
    name = "cfleet",
    version,
    about = "Run builds, tests and other commands across your own machines",
    after_help = "To set up: cfleet init, cfleet add <ssh-name>, cfleet doctor.\nAgents: read `cfleet guide setup` before setting up and `cfleet guide` before submitting work."
)]
struct Cli {
    /// Print one JSON document instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Start the list of machines, with this one in it
    Init {
        /// Create cfleet.toml for the project in this folder instead
        #[arg(long)]
        project: bool,
    },
    /// Add a machine you can reach with ssh. Checks it first
    Add(setup::Add),
    /// Check this machine and every other one, and say how to fix what fails
    Doctor {
        /// Only this machine
        machine: Option<String>,
        /// Don't contact other machines
        #[arg(long)]
        local: bool,
    },
    /// Print instructions for agents
    Guide {
        #[arg(value_parser=["use","setup"],default_value="use")]
        topic: String,
    },
    /// Run an argv in the current directory, subject to the local queue
    Here(Here),
    /// Run a command in a folder that exists on a machine, without sending files
    Queue(Direct),
    /// Run a shell command on any machine with room, in its own copy of the project
    Run(Task),
    /// Like run, but only on Macs
    Mac(Task),
    /// Say where a job would go and how long it would wait, without running it
    Where {
        #[command(subcommand)]
        kind: Plan,
    },
    /// Show the machines, and what runs and waits
    Status {
        /// Ask the machines for their load, memory and power now
        #[arg(long)]
        probe: bool,
        /// Only this machine
        machine: Option<String>,
        /// Also show who runs each job
        #[arg(long)]
        threads: bool,
    },
    /// Print a document of the API, such as status, jobs or history?hours=2
    Api {
        /// Without one, list them
        #[arg(default_value = "")]
        path: String,
    },
    /// Offer the API over HTTP, to build dashboards on. It only reads
    Serve(serve::Serve),
    /// Keep new jobs off a machine, because you need it
    Mine(Mine),
    /// Send jobs to one machine first, for a while. `free auto` ends it
    Free {
        /// Which machine, or auto
        machine: Option<String>,
        /// For how long
        #[arg(long, default_value_t = 12.0)]
        hours: f64,
    },
    /// Keep this project's jobs off a machine, for a while
    Avoid {
        /// Which machine. Without one, say what holds now
        machine: Option<String>,
        /// End it
        #[arg(long)]
        off: bool,
        /// For how long
        #[arg(long, default_value_t = 2.0)]
        hours: f64,
        /// Why, for the others who see it
        #[arg(long)]
        why: Option<String>,
    },
    /// Show what ran, where, for how long and how it ended
    Ledger {
        /// How many hours back
        #[arg(default_value_t = 24.0)]
        hours: f64,
        /// List every job. Text output always does
        #[arg(long)]
        jobs: bool,
        /// Count how jobs ended
        #[arg(long)]
        ends: bool,
        /// Count why jobs had to be on one machine
        #[arg(long)]
        reasons: bool,
        /// Count which files jobs had
        #[arg(long)]
        files: bool,
        /// Count jobs that ran again unchanged
        #[arg(long)]
        repeats: bool,
        /// Only this machine
        #[arg(long)]
        machine: Option<String>,
    },
    /// Show the end of what failed jobs printed, where machines.toml says to keep it
    Failed {
        /// The id of one job. Without one, list them
        job: Option<String>,
    },
    /// Show the paths a lane takes from the working tree, if cfleet.toml lists any
    Lane {
        lane: String,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Copy what a job would be sent into a new folder, to look at or to run --from
    Stage {
        /// The lane whose files to take
        lane: String,
        /// Where to put them: a new folder outside the project
        dest: PathBuf,
        /// With an explicit project root in place of the lane, select the source
        #[arg(value_parser=["all","own"])]
        mode: Option<String>,
        #[arg(requires = "mode")]
        paths: Vec<String>,
        #[arg(long, value_delimiter = ' ')]
        also: Vec<String>,
    },
    /// Bring back results that didn't arrive
    Fetch { lane: String },
    /// Install this program for your account, go back a version or uninstall
    Install(install::Install),
    /// List installed builds and the active version
    Version {
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
    #[command(hide = true, name = "__inspect")]
    Inspect,
    #[command(hide = true, name = "__vitals")]
    Vitals,
    #[command(hide = true, name = "__check")]
    Check,
    #[command(hide = true, name = "__ticket")]
    Ticket,
    #[command(hide = true, name = "__reap")]
    Reap { leader: i32, key: Option<String> },
    #[command(hide = true, name = "__reserve")]
    Reserve,
    #[command(hide = true, name = "__transfer")]
    Transfer {
        #[arg(last = true, required = true)]
        args: Vec<std::ffi::OsString>,
    },
    #[command(hide = true, name = "__worker")]
    Worker {
        #[arg(long)]
        local: bool,
    },
}
#[derive(Subcommand)]
enum Plan {
    Run(Task),
    Mac(Task),
}
/// One short line: it is shown in lists. Nothing is the same as leaving it out.
fn caller(s: &str) -> std::result::Result<String, String> {
    let s = s.trim();
    if s.len() > 200 || s.chars().any(char::is_control) {
        return Err("one line of at most 200 bytes".into());
    }
    Ok(s.into())
}
fn memory(s: &str) -> Result<f64> {
    let n = s.parse()?;
    ensure!(config::gigabytes(n), "expected a number of GB above 0");
    Ok(n)
}
#[derive(Args)]
struct Direct {
    /// GB this job may hold, in place of the machine's job_memory_gb
    #[arg(long,value_parser=memory)]
    memory: Option<f64>,
    /// Owner's explicit permission for this job to use one reserved machine
    #[arg(long)]
    allowed: Option<String>,
    /// Name of the machine, as in `cfleet status`
    machine: String,
    /// Project name to queue it under
    #[arg(long, default_value = "manual")]
    repo: String,
    /// Your copy of the project on the machine, by any name. The same name again reuses its build files
    #[arg(long, default_value = "default")]
    lane: String,
    /// Folder to run in
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// What to call it in the queue, in place of the command
    #[arg(long)]
    label: Option<String>,
    /// Who runs it: a person, a tool or a session. `status --threads` and the API show it
    #[arg(long, env = "CFLEET_WHO", value_parser = caller)]
    who: Option<String>,
    /// NAME=value for the job. May be repeated
    #[arg(long)]
    env: Vec<String>,
    /// Most threads it can use. It may start with half, and {threads} in the command becomes the number
    #[arg(short = 't', long, default_value_t = 4)]
    threads: u32,
    /// Go ahead of other waiting jobs, for a result somebody waits for now
    #[arg(long)]
    owner: bool,
    /// Wait until the machine is empty and keep it so, for timings
    #[arg(long)]
    alone: bool,
    /// It surely draws nothing, so it need not wait for a graphics place
    #[arg(long)]
    no_gpu: bool,
    /// No other graphics job beside it
    #[arg(long)]
    gpu_alone: bool,
    /// A look at existing files: no queue, nothing sent, 20 seconds at most
    #[arg(long,conflicts_with_all=["alone","when_away"])]
    quick: bool,
    /// Start on a machine that is on battery, too
    #[arg(long = "on-battery", alias = "lid-ok")]
    lid_ok: bool,
    /// Start only while nobody uses the machine
    #[arg(long)]
    when_away: bool,
    /// Shell command that pauses the project's jobs there while it succeeds
    #[arg(long)]
    pause_rule: Option<String>,
    /// Prefix of another tool's lock files to respect
    #[arg(long)]
    old_locks: Option<String>,
    /// Stop it after this many seconds
    #[arg(long)]
    limit: Option<u64>,
    /// normal: don't step back while the owner is active
    #[arg(long,default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    /// Program and arguments, or one shell command in quotes
    #[arg(required = true, last = true)]
    command: Vec<String>,
}
#[derive(Args)]
struct Here {
    /// GB this job may hold, in place of the machine's job_memory_gb
    #[arg(long,env="CFLEET_MEMORY",value_parser=memory)]
    memory: Option<f64>,
    /// Owner's explicit permission for this job to use one reserved machine
    #[arg(long)]
    allowed: Option<String>,
    /// Most threads it can use. It may start with half, and {threads} in the command becomes the number
    #[arg(short = 't', long, default_value_t = 6)]
    threads: u32,
    /// What to call it in the queue
    #[arg(short = 'w', long)]
    what: Option<String>,
    /// Who runs it: a person, a tool or a session. `status --threads` and the API show it
    #[arg(long, env = "CFLEET_WHO", value_parser = caller)]
    who: Option<String>,
    /// Project name to queue it under
    #[arg(short = 'p', long)]
    project: Option<String>,
    /// It surely draws nothing, so it need not wait for a graphics place
    #[arg(long, conflicts_with = "kind")]
    no_gpu: bool,
    /// Say whether it uses the graphics, in place of the project's rules
    #[arg(long,value_parser=["cpu","gpu"])]
    kind: Option<String>,
    /// Start on a machine that is on battery, too
    #[arg(long = "on-battery", alias = "lid-ok")]
    lid_ok: bool,
    /// Start only while nobody uses the machine
    #[arg(long)]
    when_away: bool,
    /// A look at existing files: no queue, nothing sent, 20 seconds at most
    #[arg(long,conflicts_with_all=["alone","when_away"])]
    quick: bool,
    /// normal: don't step back while the owner is active
    #[arg(long,default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    /// Go ahead of other waiting jobs, for a result somebody waits for now
    #[arg(long, alias = "first")]
    owner: bool,
    /// Wait until the machine is empty and keep it so, for timings
    #[arg(long)]
    alone: bool,
    /// Program and arguments, not a shell line
    #[arg(required = true, last = true)]
    argv: Vec<String>,
}
#[derive(Args)]
struct Task {
    /// GB this job may hold, in place of the machine's job_memory_gb
    #[arg(long,env="CFLEET_MEMORY",value_parser=memory)]
    memory: Option<f64>,
    /// Owner's explicit permission for this job to use one reserved machine
    #[arg(long)]
    allowed: Option<String>,
    /// A look at existing files: no queue, nothing sent, 20 seconds at most
    #[arg(long,env="CFLEET_QUICK",value_parser=clap::builder::BoolishValueParser::new(),conflicts_with_all=["alone","away","when_away"])]
    quick: bool,
    /// With --alone: wait up to 30 minutes until nobody uses the machine
    #[arg(long, env = "CFLEET_AWAY",value_parser=clap::builder::BoolishValueParser::new(), requires = "alone")]
    away: bool,
    /// Start only while nobody uses the machine
    #[arg(long, env = "CFLEET_WHEN_AWAY",value_parser=clap::builder::BoolishValueParser::new())]
    when_away: bool,
    /// Start on a machine that is on battery, too
    #[arg(long="on-battery",alias="lid-ok", env = "CFLEET_LID_OK",value_parser=clap::builder::BoolishValueParser::new())]
    lid_ok: bool,
    /// normal: don't step back while the owner is active
    #[arg(long,env="CFLEET_PRIORITY",default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    /// Who runs it: a person, a tool or a session. `status --threads` and the API show it
    #[arg(long, env = "CFLEET_WHO", value_parser = caller)]
    who: Option<String>,
    /// Stop it after this many seconds
    #[arg(long)]
    limit: Option<u64>,
    /// Your copy of the project on the machine, by any name. The same name again reuses its build files
    lane: String,
    /// Most threads it can use. It may start with half, and {threads} in the command becomes the number
    #[arg(short = 't', long, default_value_t = 6, env = "CFLEET_WANT")]
    threads: u32,
    /// Run it on this machine only
    #[arg(long, env = "CFLEET_ON")]
    on: Option<String>,
    /// Why it has to be that machine, for the record
    #[arg(long, requires = "on", env = "CFLEET_WHY")]
    why: Option<String>,
    /// Tools or systems it needs, such as rust,macos
    #[arg(long, value_delimiter = ',', env = "CFLEET_NEEDS")]
    needs: Vec<String>,
    /// Go ahead of other waiting jobs, for a result somebody waits for now
    #[arg(long, env = "CFLEET_OWNER",value_parser=clap::builder::BoolishValueParser::new())]
    owner: bool,
    /// Wait until the machine is empty and keep it so, for timings
    #[arg(long, env = "CFLEET_ALONE",value_parser=clap::builder::BoolishValueParser::new())]
    alone: bool,
    /// It needs an NVIDIA card
    #[arg(long, env = "CFLEET_CUDA",value_parser=clap::builder::BoolishValueParser::new())]
    cuda: bool,
    /// It surely draws nothing, so it need not wait for a graphics place
    #[arg(long, conflicts_with = "kind", env = "CFLEET_NOGPU",value_parser=clap::builder::BoolishValueParser::new())]
    no_gpu: bool,
    /// Say whether it uses the graphics, in place of the project's rules
    #[arg(long,value_parser=["cpu","gpu"],env="CFLEET_KIND")]
    kind: Option<String>,
    /// NAME=value for the job. May be repeated
    #[arg(long)]
    env: Vec<String>,
    /// More paths to send for a lane that lists its paths
    #[arg(long, value_delimiter = ' ', env = "CFLEET_ALSO")]
    also: Vec<String>,
    /// The project's folder (by default found from here up)
    #[arg(long)]
    root: Option<PathBuf>,
    /// Send this snapshot, made by `cfleet stage`
    #[arg(long, env = "CFLEET_FROM")]
    from: Option<PathBuf>,
    /// Bring back everything in out/, not only what changed
    #[arg(long,value_parser=["all"],env="CFLEET_FETCH")]
    fetch: Option<String>,
    /// One shell command, in quotes
    command: String,
    #[arg(hide = true)]
    words: Vec<String>,
}
#[derive(Args)]
struct Mine {
    /// Which machine (by default this one)
    machine: Option<String>,
    /// Give it back early
    #[arg(long,conflicts_with_all=["now","delay"])]
    off: bool,
    /// Also stop what runs there, within seconds
    #[arg(long, conflicts_with = "delay")]
    now: bool,
    /// Theirs after this long at the latest, such as 10m. Jobs that end in time go on
    #[arg(long="in",value_parser=duration)]
    delay: Option<u64>,
    /// For how long
    #[arg(long, default_value_t = 2.0)]
    hours: f64,
}
fn duration(s: &str) -> Result<u64, String> {
    let (v, f) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        _ => (s, 60),
    };
    if !v.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err("invalid duration".into());
    }
    v.parse::<f64>()
        .ok()
        .map(|n| n * f as f64 * 1000.)
        .filter(|n| *n > 0. && *n <= 21600000.)
        .map(|n| n.ceil() as u64)
        .ok_or("use a positive delay up to 6h".into())
}
#[cfg(test)]
thread_local!(static CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) });
fn now() -> u64 {
    #[cfg(test)]
    if let Some(at) = CLOCK.get() {
        return at;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn staged(root: &Path, p: &Project, files: &Map<PathBuf, String>, dest: &Path, as_json: bool) {
    let idle = files::idle_skips(root, p);
    if as_json {
        let bytes: u64 = files
            .keys()
            .filter_map(|f| dest.join(f).symlink_metadata().ok())
            .map(|m| m.len())
            .sum();
        output(
            json!({"folder":dest,"bytes":bytes,"files":files.keys().collect::<Vec<_>>(),
                "skipped":p.skip.iter().filter(|s| !idle.contains(s)).collect::<Vec<_>>(),
                "skip_matches_nothing":idle}),
            true,
        )
    } else {
        eprintln!("cfleet: {} files are in {}", files.len(), dest.display());
        for s in &p.skip {
            if idle.contains(s) {
                eprintln!(
                    "cfleet: WARNING: skip has {s:?}, and there is nothing of that name here, so it kept nothing back"
                )
            } else {
                eprintln!("cfleet: left out by skip: {s}")
            }
        }
    }
}
fn output(data: Value, as_json: bool) {
    if as_json {
        println!("{data}")
    } else {
        if !report::present(&data) {
            println!("{}", serde_json::to_string_pretty(&data).unwrap())
        }
    }
}
/// Say that something went wrong in cfleet itself, not in a job's command, and
/// keep it in errors.jsonl. A failure to write is no reason to fail.
fn fault(message: &str) {
    eprintln!("cfleet: {message}");
    keep_fault(message);
}
fn keep_fault(message: &str) {
    let write = || -> Result<()> {
        let dir = home()?;
        // Other machines have no settings, and get no files outside their cache.
        if !dir.join("machines.toml").try_exists()? {
            return Ok(());
        }
        let path = dir.join("errors.jsonl");
        if fs::metadata(&path).is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
            fs::rename(&path, dir.join("errors.old.jsonl"))?;
        }
        let mut line = serde_json::to_vec(&json!({
            "time": now(),
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "folder": env::current_dir().ok(),
            "action": env::args().nth(1),
            "message": message,
        }))?;
        line.push(b'\n');
        use std::os::unix::fs::OpenOptionsExt;
        fs::File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?
            .write_all(&line)?;
        Ok(())
    };
    let _ = write();
}
fn main() {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        usual(info);
        keep_fault(&info.to_string());
    }));
    let code = entry().unwrap_or_else(|e| {
        fault(&format!("{e:#}"));
        1
    });
    std::process::exit(code);
}
fn entry() -> Result<i32> {
    let mut args = env::args_os().collect::<Vec<_>>();
    // Shorthands used by scripts that predate the explicit run/mac selector.
    if args.get(1).is_some_and(|a| a == "where")
        && args
            .get(2)
            .is_some_and(|a| a != "run" && a != "mac" && a != "--help" && a != "-h")
    {
        args.insert(2, "run".into());
    }
    let here_report = args.get(1).is_some_and(|a| a == "here")
        && args.get(2).is_some_and(|a| a == "status" || a == "ledger");
    if here_report {
        args.remove(1);
        let local = Pool::load(&home()?)?.local;
        if args[1] == "ledger" {
            args.push("--machine".into());
        }
        args.push(local.into());
    }
    if args.get(1).is_some_and(|a| a == "ledger")
        && !args.iter().any(|a| a == "--machine")
        && let Some(i) = args.iter().enumerate().skip(2).find_map(|(i, a)| {
            let a = a.to_string_lossy();
            (!a.starts_with('-') && a.parse::<f64>().is_err()).then_some(i)
        })
    {
        args.insert(i, "--machine".into());
    }
    let Cli { mut action, json } = Cli::try_parse_from(&args).unwrap_or_else(|e| {
        if e.use_stderr() {
            keep_fault(&e.to_string());
        }
        e.exit()
    });
    if matches!(action, Action::Check) {
        return handoff::check_worker();
    }
    if let Action::Reap { leader, key } = action {
        process::reap(leader, key.as_deref());
        return Ok(0);
    }
    if matches!(action, Action::Reserve) {
        return handoff::serve();
    }
    if matches!(action, Action::Inspect) {
        output(limits::inspect(), true);
        return Ok(0);
    }
    if matches!(action, Action::Vitals) {
        return vitals::answer();
    }
    if let Action::Transfer { args } = action {
        return transfer::supervise(args);
    }
    if let Action::Worker { local } = action {
        return worker::serve(local);
    }
    if let Action::Version { prefix } = action {
        install::info(prefix, json)?;
        return Ok(0);
    }
    if let Action::Guide { topic } = action {
        setup::guide(&topic);
        return Ok(0);
    }
    if let Action::Install(opts) = action {
        install::apply(opts)?;
        return Ok(0);
    }
    if let Action::Here(h) = &action
        && env::var("CFLEET_ACTIVE").as_deref() == Ok("1")
    {
        use std::os::unix::process::CommandExt;
        let n = env::var("CFLEET_THREADS")?;
        let args: Vec<_> = h.argv.iter().map(|a| a.replace("{threads}", &n)).collect();
        return Err(Command::new(&args[0]).args(&args[1..]).exec().into());
    }
    let home = home()?;
    if let Action::Init { project } = action {
        return init(&home, project, json);
    }
    if let Action::Add(a) = action {
        return setup::add(&home, a, json);
    }
    let pool = Pool::load(&home)?;
    if let Some(host) = &pool.coordinator
        && !here_report
        && matches!(
            action,
            Action::Status { .. }
                | Action::Ledger { .. }
                | Action::Mine(_)
                | Action::Free { .. }
                | Action::Api { .. }
        )
    {
        ensure!(
            env::var_os("CFLEET_FORWARDED").is_none(),
            "coordinator forwarding loop"
        );
        let words = args
            .iter()
            .skip(1)
            .map(|a| a.to_str().context("invalid argument"))
            .collect::<Result<Vec<_>>>()?;
        let quoted = shlex::try_join(words).context("quote forwarded arguments")?;
        let status = files::ssh(host)
            .arg(format!("CFLEET_FORWARDED=1 .local/bin/cfleet {quoted}"))
            .status()?;
        if status.code() != Some(255) {
            return Ok(status.code().unwrap_or(1));
        }
        match &mut action {
            Action::Status { machine, probe, .. } => {
                *machine = Some(pool.local.clone());
                *probe = false;
            }
            Action::Ledger { machine, .. } => *machine = Some(pool.local.clone()),
            _ => {
                eprintln!("cfleet: coordinator unavailable. Reservation state unconfirmed.");
                return Ok(75);
            }
        }
        eprintln!("cfleet: coordinator unavailable. Showing local records only.");
    }
    match action {
        Action::Api { path } => return api::print(&home, &path),
        Action::Serve(s) => return serve::run(&home, pool, s, json),
        Action::Ticket => return ticket::serve(&home, &pool),
        Action::Doctor { machine, local } => {
            return setup::doctor(&home, &pool, machine, local, json);
        }
        Action::Queue(q) => return run::direct(&home, &pool, q),
        Action::Here(h) => return run::here(&home, &pool, h),
        Action::Run(t) => return run::task(&home, &pool, t, false, false, json),
        Action::Mac(t) => return run::task(&home, &pool, t, true, false, json),
        Action::Where { kind } => {
            let mac = matches!(kind, Plan::Mac(_));
            let (Plan::Mac(t) | Plan::Run(t)) = kind;
            return run::task(&home, &pool, t, mac, true, json);
        }
        Action::Failed { job } => {
            ensure!(
                pool.failed_output_kb.is_some() || home.join("failed").is_dir(),
                "nothing is kept of failed jobs. To change that, put failed_output_kb = 16 at the top of {}",
                home.join("machines.toml").display()
            );
            let data = tail::kept(&home, job.as_deref())?;
            match &job {
                Some(_) if !json => {
                    for row in data["failed"].as_array().into_iter().flatten() {
                        println!("{}", row["output"].as_str().unwrap_or_default().trim_end())
                    }
                }
                _ => output(data, json),
            }
        }
        Action::Lane { lane, root } => {
            let (_, p) = Project::load(root.as_deref())?;
            if json {
                output(json!({"lane":lane,"paths":p.lanes.get(&lane)}), true)
            } else {
                println!(
                    "{}",
                    match p.lanes.get(&lane) {
                        None => String::new(),
                        Some(v) if v.is_empty() => "-".into(),
                        Some(v) => v.join(" "),
                    }
                )
            }
        }
        Action::Stage {
            lane,
            dest,
            also,
            mode,
            paths,
        } => {
            if let Some(mode) = mode {
                let root = PathBuf::from(lane).canonicalize()?;
                ensure!(root.is_dir(), "expected project folder");
                let mut p = if manifest(&root).is_some() {
                    Project::load(Some(&root))?.1
                } else {
                    Project::default()
                };
                p.lanes.clear();
                if mode == "own" {
                    p.lanes.insert("stage".into(), paths);
                } else {
                    ensure!(paths.is_empty() && also.is_empty(), "paths require own");
                }
                ensure!(
                    !home.canonicalize()?.starts_with(&root),
                    "CFLEET_HOME must be outside the project"
                );
                staged(
                    &root,
                    &p,
                    &files::snapshot(&home, &root, &p, "stage", &also, &dest, false)?,
                    &dest,
                    json,
                );
            } else {
                let (root, p) = Project::load(None)?;
                ensure!(
                    !home.canonicalize()?.starts_with(&root),
                    "CFLEET_HOME must be outside the project"
                );
                staged(
                    &root,
                    &p,
                    &files::snapshot(&home, &root, &p, &lane, &also, &dest, false)?,
                    &dest,
                    json,
                );
            }
        }
        Action::Fetch { lane } => {
            let (root, p) = Project::load(None)?;
            if let Err(e) = files::fetch(&home, &pool, &root, &p.name, &lane) {
                eprintln!("cfleet: {e:#}");
                return Ok(252);
            }
        }
        other => queue::control(&home, &pool, other, json)?,
    }
    Ok(0)
}
