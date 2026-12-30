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

mod config;
mod files;
mod queue;
mod run;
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
    Lane {
        lane: String,
    },
    /// Create a snapshot in a new directory
    Stage {
        lane: String,
        dest: PathBuf,
        #[arg(long)]
        also: Vec<String>,
    },
    /// Retry unfinished result transfers
    Fetch {
        lane: String,
    },
    Version,
    #[command(hide = true, name = "__worker")]
    Worker,
}
#[derive(Subcommand)]
enum Plan {
    Run(Task),
    Mac(Task),
}
#[derive(Args)]
struct Here {
    #[arg(short = 't', long, default_value_t = 4)]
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
    lane: String,
    #[arg(short = 't', long, default_value_t = 4)]
    threads: u32,
    #[arg(long, requires = "why")]
    on: Option<String>,
    #[arg(long, requires = "on")]
    why: Option<String>,
    #[arg(long, value_delimiter = ',')]
    needs: Vec<String>,
    #[arg(long)]
    owner: bool,
    #[arg(long)]
    alone: bool,
    #[arg(long)]
    cuda: bool,
    #[arg(long, conflicts_with = "kind")]
    no_gpu: bool,
    #[arg(long,value_parser=["cpu","gpu"])]
    kind: Option<String>,
    #[arg(long)]
    env: Vec<String>,
    #[arg(long)]
    also: Vec<String>,
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long)]
    from: Option<PathBuf>,
    #[arg(long,value_parser=["all"])]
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
    if matches!(action, Action::Worker) {
        return worker::serve();
    }
    if matches!(action, Action::Version) {
        println!("cfleet {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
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
            output(json!({"lane":lane,"paths":p.lanes.get(&lane)}), json)
        }
        Action::Stage { lane, dest, also } => {
            let (root, p) = Project::load(None)?;
            files::snapshot(&root, &p, &lane, &also, &dest)?
        }
        Action::Fetch { lane } => {
            let (root, p) = Project::load(None)?;
            files::fetch(&home, &pool, &root, &p.name, &lane)?
        }
        other => queue::control(&home, &pool, other, json)?,
    }
    Ok(0)
}
