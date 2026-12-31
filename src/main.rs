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
mod store;
mod ticket;
mod transfer;
mod worker;
use config::*;
use queue::*;

#[derive(Parser)]
#[command(
    name = "cfleet",
    version,
    about = "Compute Fleet • schedule work across your own machines"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Create a local-only inventory. Add a project manifest with --project.
    Init {
        #[arg(long)]
        project: bool,
    },
    /// Validate this inventory and local prerequisites without contacting workers
    Doctor,
    /// Run an argv in the current directory, subject to the local queue
    Here(Here),
    /// Queue a command in an existing directory without sending project files
    Queue(Direct),
    /// Run a shell command on an eligible machine in an isolated project mirror
    Run(Task),
    /// Restrict a run to macOS
    Mac(Task),
    /// Predict placement without submitting work
    Where {
        #[command(subcommand)]
        kind: Plan,
    },
    /// Show queue positions and reservations
    Status {
        /// Query all enabled workers for live CPU, memory and power readings
        #[arg(long)]
        probe: bool,
        machine: Option<String>,
        #[arg(long)]
        threads: bool,
    },
    /// Reserve a machine for its owner, optionally with a hard deadline
    Mine(Mine),
    /// Prefer one machine until the preference expires
    Free {
        machine: Option<String>,
        #[arg(long, default_value_t = 12.0)]
        hours: f64,
    },
    /// Prefer other machines for this project
    Avoid {
        machine: Option<String>,
        #[arg(long)]
        off: bool,
        #[arg(long, default_value_t = 2.0)]
        hours: f64,
        #[arg(long)]
        why: Option<String>,
    },
    /// Summarize completed attempts
    Ledger {
        #[arg(default_value_t = 24.0)]
        hours: f64,
        #[arg(long)]
        jobs: bool,
        #[arg(long)]
        ends: bool,
        #[arg(long)]
        reasons: bool,
        #[arg(long)]
        files: bool,
        #[arg(long)]
        repeats: bool,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Show working-tree overrides for a lane
    Lane {
        lane: String,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Create a snapshot in a new directory
    Stage {
        lane: String,
        dest: PathBuf,
        /// With an explicit project root in place of the lane, select the source
        #[arg(value_parser=["all","own"])]
        mode: Option<String>,
        #[arg(requires = "mode")]
        paths: Vec<String>,
        #[arg(long, value_delimiter = ' ')]
        also: Vec<String>,
    },
    /// Retry unfinished result transfers
    Fetch { lane: String },
    /// Activate this build, roll back or remove its managed launcher
    Install(install::Install),
    /// List installed builds and the active version
    Version {
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
    #[command(hide = true, name = "__inspect")]
    Inspect,
    #[command(hide = true, name = "__check")]
    Check,
    #[command(hide = true, name = "__ticket")]
    Ticket,
    #[command(hide = true, name = "__reap")]
    Reap { leader: i32 },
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
    machine: String,
    #[arg(long, default_value = "manual")]
    repo: String,
    #[arg(long, default_value = "default")]
    lane: String,
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    who: Option<String>,
    #[arg(long)]
    env: Vec<String>,
    #[arg(short = 't', long, default_value_t = 4)]
    threads: u32,
    #[arg(long)]
    owner: bool,
    #[arg(long)]
    alone: bool,
    #[arg(long)]
    no_gpu: bool,
    #[arg(long)]
    gpu_alone: bool,
    #[arg(long)]
    quick: bool,
    #[arg(long)]
    lid_ok: bool,
    #[arg(long)]
    when_away: bool,
    #[arg(long)]
    pause_rule: Option<String>,
    #[arg(long)]
    old_locks: Option<String>,
    #[arg(long)]
    limit: Option<u64>,
    #[arg(long,default_value="auto",value_parser=["auto","normal"])]
    priority: String,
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
    #[arg(short = 't', long, default_value_t = 6)]
    threads: u32,
    #[arg(short = 'w', long)]
    what: Option<String>,
    #[arg(short = 'p', long)]
    project: Option<String>,
    #[arg(long, conflicts_with = "kind")]
    no_gpu: bool,
    #[arg(long,value_parser=["cpu","gpu"])]
    kind: Option<String>,
    #[arg(long)]
    lid_ok: bool,
    #[arg(long)]
    when_away: bool,
    #[arg(long,conflicts_with_all=["alone","when_away"])]
    quick: bool,
    #[arg(long,default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    #[arg(long, alias = "first")]
    owner: bool,
    #[arg(long)]
    alone: bool,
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
    #[arg(long,env="CFLEET_QUICK",value_parser=clap::builder::BoolishValueParser::new(),conflicts_with_all=["alone","away","when_away"])]
    quick: bool,
    #[arg(long, env = "CFLEET_AWAY",value_parser=clap::builder::BoolishValueParser::new(), requires = "alone")]
    away: bool,
    #[arg(long, env = "CFLEET_WHEN_AWAY",value_parser=clap::builder::BoolishValueParser::new())]
    when_away: bool,
    #[arg(long, env = "CFLEET_LID_OK",value_parser=clap::builder::BoolishValueParser::new())]
    lid_ok: bool,
    #[arg(long,env="CFLEET_PRIORITY",default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    #[arg(long)]
    limit: Option<u64>,
    lane: String,
    #[arg(short = 't', long, default_value_t = 6, env = "CFLEET_WANT")]
    threads: u32,
    #[arg(long, env = "CFLEET_ON")]
    on: Option<String>,
    #[arg(long, requires = "on", env = "CFLEET_WHY")]
    why: Option<String>,
    #[arg(long, value_delimiter = ',', env = "CFLEET_NEEDS")]
    needs: Vec<String>,
    #[arg(long, env = "CFLEET_OWNER",value_parser=clap::builder::BoolishValueParser::new())]
    owner: bool,
    #[arg(long, env = "CFLEET_ALONE",value_parser=clap::builder::BoolishValueParser::new())]
    alone: bool,
    #[arg(long, env = "CFLEET_CUDA",value_parser=clap::builder::BoolishValueParser::new())]
    cuda: bool,
    #[arg(long, conflicts_with = "kind", env = "CFLEET_NOGPU",value_parser=clap::builder::BoolishValueParser::new())]
    no_gpu: bool,
    #[arg(long,value_parser=["cpu","gpu"],env="CFLEET_KIND")]
    kind: Option<String>,
    #[arg(long)]
    env: Vec<String>,
    #[arg(long, value_delimiter = ' ', env = "CFLEET_ALSO")]
    also: Vec<String>,
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long, env = "CFLEET_FROM")]
    from: Option<PathBuf>,
    #[arg(long,value_parser=["all"],env="CFLEET_FETCH")]
    fetch: Option<String>,
    command: String,
    #[arg(hide = true)]
    words: Vec<String>,
}
#[derive(Args)]
struct Mine {
    machine: Option<String>,
    #[arg(long,conflicts_with_all=["now","delay"])]
    off: bool,
    #[arg(long, conflicts_with = "delay")]
    now: bool,
    #[arg(long="in",value_parser=duration)]
    delay: Option<u64>,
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
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
fn main() {
    let code = entry().unwrap_or_else(|e| {
        eprintln!("cfleet: {e:#}");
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
    let Cli { mut action, json } = Cli::parse_from(&args);
    if matches!(action, Action::Check) {
        return handoff::check_worker();
    }
    if let Action::Reap { leader } = action {
        process::reap(leader);
        return Ok(0);
    }
    if matches!(action, Action::Reserve) {
        return handoff::serve();
    }
    if matches!(action, Action::Inspect) {
        output(limits::inspect(), true);
        return Ok(0);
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
        return init(&home, project);
    }
    let pool = Pool::load(&home)?;
    if let Some(host) = &pool.coordinator
        && !here_report
        && matches!(
            action,
            Action::Status { .. } | Action::Ledger { .. } | Action::Mine(_) | Action::Free { .. }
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
        Action::Ticket => return ticket::serve(&home, &pool),
        Action::Doctor => {
            for name in ["rsync", "git", "ssh"] {
                ensure!(
                    Command::new(name)
                        .arg(if name == "ssh" { "-V" } else { "--version" })
                        .output()
                        .with_context(|| format!("check {name}"))?
                        .status
                        .success(),
                    "{name} unavailable"
                );
            }
            output(
                json!({"ok":true,"machines":pool.machine.keys().collect::<Vec<_>>(),"remote_probed":false}),
                json,
            )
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
                let mut p = if root.join("cfleet.toml").try_exists()? {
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
                files::snapshot(&home, &root, &p, "stage", &also, &dest)?;
            } else {
                let (root, p) = Project::load(None)?;
                ensure!(
                    !home.canonicalize()?.starts_with(&root),
                    "CFLEET_HOME must be outside the project"
                );
                files::snapshot(&home, &root, &p, &lane, &also, &dest)?;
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
