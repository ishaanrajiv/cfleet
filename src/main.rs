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
mod history;
mod install;
mod limits;
mod queue;
mod run;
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
    Lane { lane: String },
    /// Create a snapshot in a new directory
    Stage {
        lane: String,
        dest: PathBuf,
        #[arg(long)]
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
#[derive(Args)]
struct Direct {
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
    limit: Option<u64>,
    #[arg(long,default_value="auto",value_parser=["auto","normal"])]
    priority: String,
    #[arg(required = true, last = true)]
    command: Vec<String>,
}
#[derive(Args)]
struct Here {
    #[arg(short = 't', long, default_value_t = 6)]
    threads: u32,
    #[arg(short = 'w', long)]
    what: Option<String>,
    #[arg(long, alias = "first")]
    owner: bool,
    #[arg(long)]
    alone: bool,
    #[arg(required = true, last = true)]
    argv: Vec<String>,
}
#[derive(Args)]
struct Task {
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
    #[arg(long, requires = "why", env = "CFLEET_ON")]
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
    #[arg(long, env = "CFLEET_ALSO")]
    also: Vec<String>,
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long, env = "CFLEET_FROM")]
    from: Option<PathBuf>,
    #[arg(long,value_parser=["all"],env="CFLEET_FETCH")]
    fetch: Option<String>,
    command: String,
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
        _ => (s, 1),
    };
    v.parse::<u64>()
        .ok()
        .and_then(|x| x.checked_mul(f))
        .filter(|n| (1..=21600).contains(n))
        .ok_or("use 1s to 6h".into())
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
        println!("{}", serde_json::to_string_pretty(&data).unwrap())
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
    let Cli { action, json } = Cli::parse();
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
    match action {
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
        Action::Lane { lane } => {
            let (_, p) = Project::load(None)?;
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
        Action::Stage { lane, dest, also } => {
            let (root, p) = Project::load(None)?;
            files::snapshot(&root, &p, &lane, &also, &dest)?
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
