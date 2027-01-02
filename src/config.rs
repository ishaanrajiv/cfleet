use crate::*;
use regex::Regex;
use std::os::unix::fs::DirBuilderExt;

pub fn home() -> Result<PathBuf> {
    let dir = if let Some(v) = env::var_os("CFLEET_HOME") {
        PathBuf::from(v)
    } else {
        PathBuf::from(env::var_os("HOME").context("no HOME")?).join(".config/cfleet")
    };
    ensure!(dir.is_absolute(), "CFLEET_HOME must be absolute");
    Ok(dir)
}
/// Another name project settings may have, from machines.toml.
static OTHER_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The settings file in this very folder. cfleet.toml wins.
pub fn manifest(dir: &Path) -> Option<PathBuf> {
    ["cfleet.toml"]
        .into_iter()
        .chain(OTHER_NAME.get().map(String::as_str))
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}
pub fn mkdir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}
pub fn init(dir: &Path, project: bool, json: bool) -> Result<i32> {
    let (path, data) = if project {
        let dir = env::current_dir()?;
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .context("need a project directory")?;
        // A folder may be called what a project may not.
        let name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let name = name.trim_matches(['-', '_']);
        valid(name)?;
        (
            PathBuf::from("cfleet.toml"),
            format!("name = {name:?}\n{}", include_str!("project.toml")),
        )
    } else {
        mkdir(dir)?;
        (dir.join("machines.toml"), inventory())
    };
    fs::File::create_new(&path)
        .with_context(|| format!("create {}", path.display()))?
        .write_all(data.as_bytes())?;
    if json {
        output(json!({"created":path}), true)
    } else {
        println!("Created {}", path.display());
    }
    Ok(0)
}
pub fn inventory() -> String {
    let cores = thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    format!(
        "local = \"local\"\n\n[machine.local]\nos = {:?}\nthreads = {} # of {cores}\nslots = 2\n",
        env::consts::OS,
        setup::share(cores)
    )
}
pub fn valid(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 80
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "invalid name {name:?}"
    );
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub coordinator: Option<String>,
    pub offline_wait_secs: Option<u64>,
    pub project_file: Option<String>,
    /// How much of a failed job's output to keep. Nothing without it.
    pub failed_output_kb: Option<u32>,
    /// Whether a machine that is known to be faster goes before `order`.
    #[serde(default = "yes")]
    pub by_speed: bool,
    pub local: String,
    pub machine: Map<String, Machine>,
}
pub fn ssh_alias(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b))
}
fn yes() -> bool {
    true
}
fn one() -> u32 {
    1
}
fn even() -> f64 {
    1.
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// Its name for people, where the one commands take isn't enough.
    pub label: Option<String>,
    pub description: Option<String>,
    pub os: String,
    pub ssh: Option<String>,
    pub threads: u32,
    pub most: Option<u32>,
    #[serde(default = "one")]
    pub slots: u32,
    #[serde(default = "one")]
    pub gpu_slots: u32,
    #[serde(default)]
    pub has: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub order: i32,
    /// How fast it is beside the others, until the ledger knows better.
    #[serde(default = "even")]
    pub speed: f64,
    pub never: Option<String>,
    #[serde(default)]
    pub limits: limits::Limits,
    #[serde(default)]
    pub leaves: bool,
    #[serde(default)]
    pub shared: Vec<String>,
    pub may: Option<Vec<String>>,
    /// Where lanes are kept, from the home folder, as <project>-<lane>.
    pub mirrors: Option<String>,
}
/// Whether it can be a memory limit.
pub fn gigabytes(n: f64) -> bool {
    n.is_finite() && (0.01..=1e6).contains(&n)
}
impl Pool {
    pub fn load(dir: &Path) -> Result<Self> {
        let raw = fs::read_to_string(dir.join("machines.toml"))
            .context("read machines.toml (run cfleet init first)")?;
        let pool = Self::parse(&raw)?;
        if let Some(name) = &pool.project_file {
            let _ = OTHER_NAME.set(name.clone());
        }
        Ok(pool)
    }
    /// Machines that the file no longer offers, for one that waits for long.
    pub fn gone(&self, dir: &Path) -> Vec<String> {
        // While somebody edits it, what was known goes on.
        let Ok(new) = Self::load(dir) else {
            return vec![];
        };
        let offered = |n: &String| new.machine.get(n).is_some_and(|m| m.enabled);
        self.machine
            .keys()
            .filter(|n| !offered(n))
            .cloned()
            .collect()
    }
    pub fn parse(raw: &str) -> Result<Self> {
        let pool: Self = toml::from_str(raw)?;
        pool.check(&pool.local)?;
        if let Some(host) = &pool.coordinator {
            ensure!(ssh_alias(host), "invalid coordinator SSH alias");
        }
        if let Some(name) = &pool.project_file {
            ensure!(
                name.ends_with(".toml") && !name.contains('/'),
                "project_file is a file name that ends with .toml"
            );
        }
        ensure!(
            pool.failed_output_kb
                .is_none_or(|kb| (1..=1024).contains(&kb)),
            "failed_output_kb is a number from 1 to 1024"
        );
        let mut hosts = std::collections::BTreeSet::new();
        for (name, m) in &pool.machine {
            ensure!(name != "auto", "auto is reserved");
            valid(name)?;
            ensure!(
                matches!(m.os.as_str(), "linux" | "macos"),
                "{name}: expected linux or macos"
            );
            ensure!(
                m.speed.is_finite() && (0.01..=100.).contains(&m.speed),
                "{name}: speed is a number from 0.01 to 100, and 1 is usual"
            );
            for (key, text) in [("label", &m.label), ("description", &m.description)] {
                ensure!(
                    text.as_ref().is_none_or(|s| {
                        !s.trim().is_empty() && s.len() <= 200 && !s.contains(char::is_control)
                    }),
                    "{name}: {key} is one line of text, 200 bytes at most"
                );
            }
            ensure!(
                m.threads > 0 && m.slots > 0 && m.most != Some(0),
                "{name}: invalid capacity"
            );
            ensure!(
                !m.limits.systemd_scope || m.os == "linux",
                "{name}: systemd_scope needs Linux"
            );
            ensure!(
                m.limits
                    .job_memory_gb
                    .is_none_or(|n| m.limits.systemd_scope && gigabytes(n)),
                "{name}: job_memory_gb is a number of GB above 0, and needs systemd_scope"
            );
            ensure!(
                !(m.limits.mains_only && m.limits.battery_ok),
                "{name}: choose mains_only or battery_ok"
            );
            if *name == pool.local {
                ensure!(
                    m.ssh.is_none() && m.os == env::consts::OS,
                    "local must match the host and have no ssh target"
                )
            } else {
                let host = m.ssh.as_deref().context("remote requires an ssh alias")?;
                ensure!(hosts.insert(host) && ssh_alias(host), "invalid ssh target")
            }
            if let Some(may) = &m.may {
                ensure!(
                    may.iter()
                        .all(|kind| matches!(kind.as_str(), "cpu" | "draw" | "timing" | "cuda")),
                    "{name}: unknown job class"
                );
            }
            if let Some(folder) = &m.mirrors {
                files::safe_folder(folder).with_context(|| format!("{name}: mirrors"))?;
            }
            if let Some(r) = &m.never {
                Regex::new(r)?;
            }
        }
        Ok(pool)
    }
    pub fn check(&self, name: &str) -> Result<()> {
        ensure!(self.machine.contains_key(name), "unknown machine {name}");
        Ok(())
    }
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Project {
    pub name: String,
    #[serde(deserialize_with = "lane_paths")]
    pub lanes: Map<String, Vec<String>>,
    pub skip: Vec<String>,
    pub allow_private: Vec<String>,
    pub needs: Map<String, String>,
    pub only: Map<String, String>,
    /// Names for kinds of work, whose speed is learned together.
    pub kinds: Map<String, String>,
    pub env: Map<String, String>,
    pub draws: Option<String>,
    pub never_draws: Option<String>,
    pub linux: Option<String>,
    pub playing: Option<String>,
    pub tools: Option<String>,
    pub old_locks: Option<String>,
    pub seed: Option<String>,
    pub shared: Vec<String>,
}
fn lane_paths<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Map<String, Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Paths {
        Words(String),
        List(Vec<String>),
    }
    Ok(Map::<String, Paths>::deserialize(input)?
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                match v {
                    Paths::Words(s) => s.split_whitespace().map(str::to_owned).collect(),
                    Paths::List(v) => v,
                },
            )
        })
        .collect())
}
pub struct Placement {
    pub eligible: Vec<String>,
    pub reasons: Map<String, String>,
    pub gpu: bool,
    pub cuda: bool,
}
impl Project {
    pub fn load(root: Option<&Path>) -> Result<(PathBuf, Self)> {
        let cwd = env::current_dir()?;
        let root = root.unwrap_or(&cwd).canonicalize()?;
        let (root, file) = root
            .ancestors()
            .find_map(|d| Some((d, manifest(d)?)))
            .context("no cfleet.toml in this project")?;
        let mut p: Self = toml::from_str(&fs::read_to_string(&file)?)
            .with_context(|| format!("read {}", file.display()))?;
        valid(&p.name)?;
        // What is written another way would match nothing, and be sent.
        for s in &mut p.skip {
            let path: PathBuf = Path::new(s.trim_matches('/')).components().collect();
            let path = path.strip_prefix(".").unwrap_or(&path);
            ensure!(
                path.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && path != Path::new(""),
                "skip: {s:?} isn't a path inside the project"
            );
            *s = path.to_str().context("skip")?.to_owned();
        }
        for r in p
            .needs
            .values()
            .chain(p.only.values())
            .chain(p.kinds.values())
            .chain(p.tools.iter())
            .chain(p.draws.iter())
            .chain(p.never_draws.iter())
            .chain(p.linux.iter())
        {
            Regex::new(r)?;
        }
        Ok((root.to_owned(), p))
    }
    /// The kind of work a command is: what the project calls it, or its programs.
    pub fn kind(&self, command: &str) -> String {
        let named = |(_, r): &(&String, &String)| Regex::new(r).unwrap().is_match(command);
        match self.kinds.iter().find(named) {
            Some((name, _)) => name.clone(),
            None => classify::kind(command),
        }
    }
    pub fn eligible(&self, pool: &Pool, t: &Task, mac: bool) -> Result<Placement> {
        valid(&t.lane)?;
        if let Some(name) = &t.on {
            pool.check(name)?;
            if !t.quick && t.allowed.is_none() && t.why.as_ref().is_none_or(|s| s.trim().is_empty())
            {
                eprintln!("cfleet: pinned to {name}. Add --why to record the reason.");
            }
        }
        let restricted = std::iter::once(t.command.clone())
            .chain(self.env.iter().map(|(k, v)| format!("{k}={v}")))
            .collect::<Vec<_>>()
            .join(" ");
        let matches = |r: &str| Regex::new(r).unwrap().is_match(&restricted);
        let mut needs = t.needs.clone();
        for (k, r) in &self.needs {
            if matches(r) {
                needs.push(k.clone())
            }
        }
        if t.cuda {
            needs.push("nvidia".into())
        }
        let cuda = t.cuda || needs.iter().any(|n| n == "nvidia");
        ensure!(!mac || !cuda, "CUDA requires run on Linux");
        let mac = mac
            || needs.iter().any(|n| {
                n != "any"
                    && n != "nvidia"
                    && n != "linux"
                    && !pool
                        .machine
                        .values()
                        .any(|m| m.os == "linux" && m.has.contains(n))
            });
        let gpu = cuda
            || t.kind.as_deref() == Some("gpu")
            || (!t.no_gpu
                && t.kind.is_none()
                && !classify::compile_only(&t.command)
                && (self.tools.as_deref().is_some_and(matches)
                    || self.draws.as_deref().is_some_and(matches)
                    || (mac && !self.never_draws.as_deref().is_some_and(matches))));
        let kind = if cuda {
            "cuda"
        } else if t.alone && mac {
            "timing"
        } else if gpu {
            "draw"
        } else {
            "cpu"
        };
        let only: Vec<_> = self
            .only
            .iter()
            .filter(|(_, r)| matches(r))
            .map(|(k, _)| k)
            .collect();
        let mut ok = vec![];
        let mut why = Map::new();
        for (name, m) in &pool.machine {
            let missing = needs.iter().find(|n| {
                !matches!(n.as_str(), "any")
                    && **n != m.os
                    && !(n.as_str() == "mac" && m.os == "macos")
                    && !m.has.contains(n)
            });
            let reason = if !m.enabled {
                "disabled".into()
            } else if cuda && m.os != "linux" {
                "requires Linux".into()
            } else if mac && m.os != "macos" {
                "requires macOS".into()
            } else if !only.is_empty() && !only.contains(&name) {
                "project restriction".into()
            } else if t.on.as_ref().is_some_and(|n| n != name) {
                "pinned elsewhere".into()
            } else if m
                .never
                .as_ref()
                .is_some_and(|r| Regex::new(r).unwrap().is_match(&restricted))
            {
                "machine restriction".into()
            } else if m.may.as_ref().is_some_and(|v| !v.iter().any(|k| k == kind)) {
                format!("does not take {kind} jobs")
            } else if m.os == "linux"
                && m.ssh.is_some()
                && t.on.is_none()
                && needs.is_empty()
                && !self.linux.as_deref().is_some_and(matches)
            {
                "outside linux allowlist".into()
            } else if let Some(n) = missing {
                format!("missing {n}")
            } else if gpu && m.gpu_slots == 0 {
                "no GPU slots".into()
            } else {
                ok.push(name.clone());
                continue;
            };
            why.insert(name.clone(), reason);
        }
        ok.sort_by_key(|k| pool.machine[k].order);
        Ok(Placement {
            eligible: ok,
            reasons: why,
            gpu,
            cuda,
        })
    }
}
