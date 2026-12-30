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
pub fn mkdir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}
pub fn init(dir: &Path, project: bool) -> Result<i32> {
    let (path, data) = if project {
        let dir = env::current_dir()?;
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .context("need a project directory")?;
        valid(name)?;
        (PathBuf::from("cfleet.toml"), format!("name = {name:?}\n"))
    } else {
        mkdir(dir)?;
        (
            dir.join("machines.toml"),
            format!(
                "local = \"local\"\n\n[machine.local]\nos = \"{}\"\nthreads = 4\nslots = 2\n",
                env::consts::OS
            ),
        )
    };
    fs::File::create_new(&path)
        .with_context(|| format!("create {}", path.display()))?
        .write_all(data.as_bytes())?;
    println!("Created {}", path.display());
    Ok(0)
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
    pub local: String,
    pub machine: Map<String, Machine>,
}
fn yes() -> bool {
    true
}
fn one() -> u32 {
    1
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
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
    pub never: Option<String>,
    pub may: Option<Vec<String>>,
}
impl Pool {
    pub fn load(dir: &Path) -> Result<Self> {
        let raw = fs::read_to_string(dir.join("machines.toml"))
            .context("read machines.toml (run cfleet init first)")?;
        let pool: Self = toml::from_str(&raw)?;
        pool.check(&pool.local)?;
        let mut hosts = std::collections::BTreeSet::new();
        for (name, m) in &pool.machine {
            ensure!(name != "auto", "auto is reserved");
            valid(name)?;
            ensure!(
                matches!(m.os.as_str(), "linux" | "macos"),
                "{name}: expected linux or macos"
            );
            ensure!(
                m.threads > 0 && m.slots > 0 && m.most != Some(0),
                "{name}: invalid capacity"
            );
            if *name == pool.local {
                ensure!(
                    m.ssh.is_none() && m.os == env::consts::OS,
                    "local must match the host and have no ssh target"
                )
            } else {
                let host = m.ssh.as_deref().context("remote requires an ssh alias")?;
                ensure!(
                    hosts.insert(host)
                        && !host.is_empty()
                        && !host.starts_with('-')
                        && host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b)),
                    "invalid ssh target"
                )
            }
            if let Some(may) = &m.may {
                ensure!(
                    may.iter()
                        .all(|kind| matches!(kind.as_str(), "cpu" | "draw" | "timing" | "cuda")),
                    "{name}: unknown job class"
                );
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
    pub lanes: Map<String, Vec<String>>,
    pub skip: Vec<String>,
    pub needs: Map<String, String>,
    pub only: Map<String, String>,
    pub env: Map<String, String>,
    pub draws: Option<String>,
    pub never_draws: Option<String>,
    pub linux: Option<String>,
}
impl Project {
    pub fn load(root: Option<&Path>) -> Result<(PathBuf, Self)> {
        let cwd = env::current_dir()?;
        let root = root.unwrap_or(&cwd).canonicalize()?;
        let root = root
            .ancestors()
            .find(|d| d.join("cfleet.toml").is_file())
            .context("no cfleet.toml in this project")?;
        let p: Self = toml::from_str(&fs::read_to_string(root.join("cfleet.toml"))?)?;
        valid(&p.name)?;
        for r in p
            .needs
            .values()
            .chain(p.only.values())
            .chain(p.draws.iter())
            .chain(p.never_draws.iter())
            .chain(p.linux.iter())
        {
            Regex::new(r)?;
        }
        Ok((root.to_owned(), p))
    }
    pub fn eligible(
        &self,
        pool: &Pool,
        t: &Task,
        mac: bool,
    ) -> Result<(Vec<String>, Map<String, String>, bool)> {
        valid(&t.lane)?;
        if let Some(name) = &t.on {
            pool.check(name)?;
            ensure!(
                t.why.as_ref().is_some_and(|s| !s.trim().is_empty()),
                "give a reason for --on"
            )
        }
        let matches = |r: &str| Regex::new(r).unwrap().is_match(&t.command);
        let mut needs = t.needs.clone();
        for (k, r) in &self.needs {
            if matches(r) {
                needs.push(k.clone())
            }
        }
        if t.cuda {
            needs.push("nvidia".into())
        }
        let gpu = t.cuda
            || t.kind.as_deref() == Some("gpu")
            || (!t.no_gpu
                && t.kind.is_none()
                && (self.draws.as_deref().is_some_and(matches)
                    || (mac && !self.never_draws.as_deref().is_some_and(matches))));
        let kind = if t.cuda {
            "cuda"
        } else if t.alone && mac {
            "timing"
        } else if gpu {
            "draw"
        } else {
            "cpu"
        };
        let restricted = std::iter::once(t.command.clone())
            .chain(self.env.iter().map(|(k, v)| format!("{k}={v}")))
            .collect::<Vec<_>>()
            .join(" ");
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
        Ok((ok, why, gpu))
    }
}
