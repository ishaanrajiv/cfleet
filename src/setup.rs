// Setting up: machines are added and checked by commands, so that neither a
// person nor an agent has to guess at an inventory. Every problem says its fix.
use crate::*;

#[derive(Args)]
pub struct Add {
    /// What you would pass to ssh: a Host from ~/.ssh/config, or user@host
    ssh: String,
    /// What to call it here (by default from the SSH name)
    #[arg(long)]
    name: Option<String>,
    /// Threads all jobs there may use together (by default three quarters)
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    threads: Option<u32>,
    /// Jobs that may run there at once
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u32).range(1..))]
    slots: u32,
    /// Look at the machine and print the entry, but change nothing on either side
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct Check {
    pub machine: String,
    pub check: &'static str,
    /// ok, note (works, but worth knowing) or failed
    pub state: &'static str,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Problem {
    pub check: &'static str,
    pub detail: String,
    pub fix: String,
}
impl Problem {
    pub fn new(check: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            check,
            detail: detail.into(),
            fix: fix.into(),
        }
    }
    fn at(self, machine: &str) -> Check {
        Check {
            machine: machine.into(),
            check: self.check,
            state: "failed",
            detail: self.detail,
            fix: Some(self.fix),
        }
    }
}
#[derive(Debug, Default, Serialize)]
pub struct Found {
    pub os: String,
    pub arch: String,
    pub cores: u32,
    pub has: Vec<String>,
    pub battery: bool,
}

/// What ssh's own message means, and what to do about it.
fn explain(host: &str, said: &str) -> Problem {
    let has = |s: &str| said.contains(s);
    let (detail, fix) = if has("Could not resolve hostname") {
        (
            "no machine has that name",
            format!("Check the spelling, or add a `Host {host}` entry to ~/.ssh/config"),
        )
    } else if has("IDENTIFICATION HAS CHANGED") {
        (
            "its host key is not the one ssh knows",
            "Stop here. A person has to find out why it changed (a reinstall, or another machine answering) before anyone connects".into(),
        )
    } else if has("Host key verification failed") {
        (
            "ssh doesn't know its host key yet",
            format!(
                "A person runs `ssh {host}` once, compares the fingerprint with the machine's own, and accepts it"
            ),
        )
    } else if has("Permission denied") || has("Too many authentication failures") {
        (
            "it refused the login",
            format!(
                "Login has to work without a password prompt: `ssh-copy-id {host}`, and load a key with a passphrase into ssh-agent"
            ),
        )
    } else if has("Connection refused") {
        (
            "it is on, but runs no SSH server",
            "Start one. On a Mac: System Settings > General > Sharing > Remote Login".into(),
        )
    } else if has("timed out") || has("No route to host") || has("unreachable") {
        (
            "it doesn't answer",
            "Wake it up or turn it on, and check that both are on the same network or VPN".into(),
        )
    } else {
        let last = said.lines().rfind(|l| !l.trim().is_empty());
        return Problem::new(
            "ssh",
            last.unwrap_or("the connection failed").trim(),
            format!("Run `ssh -v {host} true` and fix what it reports"),
        );
    };
    Problem::new("ssh", detail, fix)
}

// Tools count only if a job would find them: in the PATH that jobs get there.
const LOOK: &str = r#"uname -sm
echo "cores $(getconf _NPROCESSORS_ONLN)"
PATH="/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$PATH"
for t in rsync sha256sum shasum bash zsh cargo node go nvidia-smi bun uv python3 ffmpeg blender docker; do
  if command -v $t >/dev/null 2>&1; then echo "tool $t"; fi
done
if [ "$(uname -s)" = Darwin ]; then
  case "$(xcode-select -p 2>/dev/null)" in
    *.app/*) echo "tool xcode"; echo "tool swift";;
    ?*) echo "tool swift";;
  esac
  case "$(pmset -g batt 2>/dev/null)" in *"Battery Power"*) echo battery;; esac
elif command -v swift >/dev/null 2>&1; then echo "tool swift"
fi
"#;

/// Looks at a machine and changes nothing there.
pub fn reach(host: &str) -> std::result::Result<Found, Problem> {
    let out = files::ssh_alone(host)
        .arg(LOOK)
        .output()
        .map_err(|e| Problem::new("ssh", format!("ssh: {e}"), "Install OpenSSH's client"))?;
    let said = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(255) {
        return Err(explain(host, &said));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let shell = || {
        Problem::new(
            "shell",
            "its login shell didn't run a plain POSIX script",
            "Give the account sh, bash or zsh as its login shell, and let its startup files print nothing",
        )
    };
    let mut lines = text.lines();
    let first = lines.next().ok_or_else(shell)?;
    let (os, arch) = worker::platform(first).ok_or_else(|| {
        if first.starts_with("Linux ") || first.starts_with("Darwin ") {
            Problem::new(
                "platform",
                format!("{first} isn't supported"),
                "Use Linux on x86-64 or Arm64, or a Mac with Apple silicon",
            )
        } else {
            shell()
        }
    })?;
    let mut found = Found {
        os: os.into(),
        arch: arch.into(),
        ..Default::default()
    };
    let mut tools = vec![];
    for line in lines {
        match line.split_once(' ') {
            Some(("cores", n)) => found.cores = n.trim().parse().unwrap_or(0),
            Some(("tool", t)) => tools.push(t),
            None if line == "battery" => found.battery = true,
            _ => (),
        }
    }
    if found.cores == 0 {
        return Err(shell());
    }
    let have = |t: &str| tools.contains(&t);
    if !have("rsync") {
        return Err(Problem::new(
            "rsync",
            "it has no rsync",
            "Install it there, for example `sudo apt install rsync`",
        ));
    }
    if !have("sha256sum") && !have("shasum") {
        return Err(Problem::new(
            "sha256",
            "it has neither sha256sum nor shasum",
            "Install coreutils there",
        ));
    }
    let shell = if os == "macos" { "zsh" } else { "bash" };
    if !have(shell) {
        return Err(Problem::new(
            "shell",
            format!("it has no {shell}, which runs the jobs"),
            format!("Install {shell} there"),
        ));
    }
    for (tool, name) in [
        ("cargo", "rust"),
        ("node", "node"),
        ("go", "go"),
        ("swift", "swift"),
        ("xcode", "xcode"),
        ("nvidia-smi", "nvidia"),
        ("bun", "bun"),
        ("uv", "uv"),
        ("python3", "python"),
        ("ffmpeg", "ffmpeg"),
        ("blender", "blender"),
        ("docker", "docker"),
    ] {
        if have(tool) {
            found.has.push(name.into())
        }
    }
    Ok(found)
}
/// Sends the worker if it isn't there, and runs it once.
fn start(home: &Path, host: &str, os: &str) -> std::result::Result<(), Problem> {
    let result = (|| -> Result<()> {
        let bin = worker::prepare(home, host, "probe", os)?;
        let out = files::ssh(host)
            .arg(format!("exec {bin} --version"))
            .output()?;
        ensure!(
            out.status.success(),
            "it doesn't run there: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        ensure!(
            out.stdout.trim_ascii() == concat!("cfleet ", env!("CARGO_PKG_VERSION")).as_bytes(),
            "it is of another version than this cfleet"
        );
        Ok(())
    })();
    result.map_err(|e| {
        let fix = if e.is::<worker::NoBuild>() {
            "Install cfleet from a release archive, which brings the builds for every platform. From source: see CONTRIBUTING.md"
        } else {
            "Check the free space in the account's home folder, that programs may run from ~/.cache, and that both sides use builds of one release"
        };
        Problem::new("worker", format!("{e:#}"), fix)
    })
}
fn machine(home: &Path, name: &str, m: &Machine) -> Vec<Check> {
    let ok = |check, detail: String| Check {
        machine: name.into(),
        check,
        state: "ok",
        detail,
        fix: None,
    };
    let host = m.ssh.as_deref().unwrap();
    let found = match reach(host) {
        Ok(f) => f,
        Err(p) => return vec![p.at(name)],
    };
    let mut checks = vec![ok("ssh", format!("`ssh {host}` works without a prompt"))];
    if found.os != m.os {
        checks.push(
            Problem::new(
                "platform",
                format!("it runs {}, but the inventory says {}", found.os, m.os),
                format!("Set os = {:?} for it in machines.toml", found.os),
            )
            .at(name),
        );
        return checks;
    }
    checks.push(ok("platform", format!("{} on {}", found.os, found.arch)));
    checks.push(match start(home, host, &m.os) {
        Ok(()) => ok("worker", "cfleet runs there".into()),
        Err(p) => p.at(name),
    });
    if m.threads > found.cores {
        checks.push(Check {
            state: "note",
            fix: Some(format!("Set threads to {} or fewer", found.cores)),
            ..ok(
                "threads",
                format!(
                    "it has {} cores, and jobs may use {}",
                    found.cores, m.threads
                ),
            )
        });
    }
    if found.battery && !m.limits.battery_ok {
        checks.push(battery(name));
    }
    checks
}
fn battery(name: &str) -> Check {
    Check {
        machine: name.into(),
        check: "power",
        state: "note",
        detail: "it is on battery, so jobs wait for the charger".into(),
        fix: Some("Plug it in, pass --on-battery with a job that its owner wants now, or set battery_ok = true in the machine's limits".into()),
    }
}
fn local(name: &str, project: Option<&(PathBuf, Project)>) -> Vec<Check> {
    let mut checks = vec![];
    for (tool, flag) in [("ssh", "-V"), ("rsync", "--version"), ("git", "--version")] {
        let works = Command::new(tool)
            .arg(flag)
            .output()
            .is_ok_and(|o| o.status.success());
        checks.push(if works {
            Check {
                machine: name.into(),
                check: tool,
                state: "ok",
                detail: "found".into(),
                fix: None,
            }
        } else {
            Problem::new(
                tool,
                "not found, or it doesn't run",
                format!("Install {tool}"),
            )
            .at(name)
        });
    }
    if let Some((root, p)) = project {
        for s in files::idle_skips(root, p) {
            checks.push(Check {
                machine: name.into(),
                check: "project",
                state: "note",
                detail: format!("skip has {s:?}, and there is nothing of that name, so it keeps nothing back"),
                fix: Some("Write the path from the project's folder exactly, without patterns. Fine if only other machines have it".into()),
            });
        }
    }
    if let Some((root, _)) = project
        && !ignored(root)
    {
        checks.push(Check {
            machine: name.into(),
            check: "project",
            state: "note",
            detail: "git doesn't ignore out/, where results arrive".into(),
            fix: Some("Add a line `/out/` to .gitignore".into()),
        });
    }
    checks
}
/// Whether results stay out of commits. True without a repository.
fn ignored(root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", "out/x"])
        .output()
        .is_ok_and(|o| o.status.code() != Some(1))
}
fn show(checks: &[Check]) {
    for c in checks {
        println!("{:<7} {}: {}. {}", c.state, c.machine, c.check, c.detail);
        if let Some(fix) = &c.fix {
            println!("        -> {fix}")
        }
    }
}
/// Every machine at once, so the slowest one sets the time.
pub fn doctor(
    home: &Path,
    pool: &Pool,
    only: Option<String>,
    near: bool,
    json: bool,
) -> Result<i32> {
    if let Some(n) = &only {
        pool.check(n)?
    }
    let wanted = |n: &String| only.as_ref().is_none_or(|k| k == n);
    let mut checks = vec![];
    if wanted(&pool.local) {
        let project = Project::load(None).ok();
        checks.extend(local(&pool.local, project.as_ref()));
    }
    let remote = pool
        .machine
        .iter()
        .filter(|(n, m)| m.ssh.is_some() && wanted(n));
    let (on, off): (Vec<_>, Vec<_>) = remote.partition(|(_, m)| m.enabled && !near);
    checks.extend(thread::scope(|s| {
        let all: Vec<_> = on
            .iter()
            .map(|(n, m)| s.spawn(move || machine(home, n, m)))
            .collect();
        all.into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    }));
    for (n, m) in off {
        checks.push(Check {
            machine: n.clone(),
            check: "ssh",
            state: "note",
            detail: if m.enabled {
                "not checked, because of --local"
            } else {
                "not checked, because it is disabled"
            }
            .into(),
            fix: None,
        });
    }
    let failed = checks.iter().filter(|c| c.state == "failed").count();
    if json {
        output(
            json!({"ok":failed==0,"config":home.join("machines.toml"),"checks":checks}),
            true,
        )
    } else {
        show(&checks);
        println!(
            "{}",
            match failed {
                0 => "Everything works.".into(),
                1 => "1 problem.".into(),
                n => format!("{n} problems."),
            }
        );
    }
    Ok((failed > 0) as i32)
}
/// Why a machine that didn't answer didn't. None if it does now.
pub fn diagnose(home: &Path, host: &str, os: &str) -> Option<Problem> {
    match reach(host) {
        Err(p) => Some(p),
        Ok(_) => start(home, host, os).err(),
    }
}
/// The same in one line.
pub fn why_offline(home: &Path, host: &str, os: &str) -> Option<String> {
    diagnose(home, host, os).map(|p| format!("{}. {}", p.detail, p.fix))
}

fn name_for(host: &str) -> Option<String> {
    let host = host.rsplit('@').next()?;
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let name = host.split('.').next()?.to_lowercase();
    valid(&name).is_ok().then_some(name)
}
pub fn add(home: &Path, a: Add, json: bool) -> Result<i32> {
    ensure!(
        ssh_alias(&a.ssh),
        "{:?} isn't an SSH name. Ports, keys and jump hosts belong in ~/.ssh/config",
        a.ssh
    );
    let path = home.join("machines.toml");
    let fresh = !path.try_exists()?;
    let old = if fresh {
        inventory()
    } else {
        fs::read_to_string(&path)?
    };
    let pool = Pool::parse(&old)?;
    let finish = |added: bool, name: &str, entry: &str, checks: &[Check]| {
        if json {
            output(
                json!({"added":added,"name":name,"config":path,"entry":entry,"checks":checks}),
                true,
            )
        } else {
            show(checks);
        }
    };
    // Running it twice is fine: a script or an agent may not know that it did.
    if let Some((name, _)) = pool
        .machine
        .iter()
        .find(|(_, m)| m.ssh.as_ref() == Some(&a.ssh))
    {
        finish(false, name, "", &[]);
        if !json {
            println!(
                "{} is already there as {name}. `cfleet doctor {name}` checks it.",
                a.ssh
            );
        }
        return Ok(0);
    }
    let name = match a.name.clone().or_else(|| name_for(&a.ssh)) {
        Some(n) => n,
        None => bail!("give it a name: cfleet add {} --name <name>", a.ssh),
    };
    valid(&name)?;
    ensure!(
        !pool.machine.contains_key(&name),
        "there is a machine {name} already. Choose another with --name"
    );
    let failed = |p: Problem| {
        finish(false, &name, "", &[p.at(&name)]);
        if !json {
            println!("Nothing was added.")
        }
        Ok(1)
    };
    let found = match reach(&a.ssh) {
        Ok(f) => f,
        Err(p) => return failed(p),
    };
    if !a.dry_run
        && let Err(p) = {
            // Also the place of the shared connection.
            mkdir(home)?;
            start(home, &a.ssh, &found.os)
        }
    {
        return failed(p);
    }
    let threads = a.threads.unwrap_or(share(found.cores));
    let entry = format!(
        "[machine.{name}]\nssh = {:?}\nos = {:?}\nthreads = {threads} # of {}\nslots = {}\nhas = {:?}\n",
        a.ssh, found.os, found.cores, a.slots, found.has
    );
    let text = format!("{}\n\n{entry}", old.trim_end());
    Pool::parse(&text).context("the entry doesn't fit machines.toml, which is unchanged")?;
    let mut checks = vec![];
    if found.battery {
        checks.push(battery(&name))
    }
    if a.dry_run {
        finish(false, &name, &entry, &checks);
        if !json {
            print!("Would add to {}:\n\n{entry}", path.display());
        }
        return Ok(0);
    }
    let temp = tempfile::NamedTempFile::new_in(home)?;
    temp.as_file().write_all(text.as_bytes())?;
    if fresh {
        temp.persist_noclobber(&path)?;
    } else {
        temp.as_file()
            .set_permissions(path.metadata()?.permissions())?;
        // An editor or another add may have been quicker.
        ensure!(
            fs::read_to_string(&path)? == old,
            "machines.toml changed meanwhile. Run it again"
        );
        temp.persist(path.canonicalize()?)?;
    }
    finish(true, &name, &entry, &checks);
    if !json {
        println!("Added {name} to {}:\n\n{entry}", path.display());
        println!(
            "{}Try it in a project: cfleet run hello --on {name} --why 'first job'{} 'uname -a'",
            if found.battery {
                format!(
                    "If battery never matters there, add below its entry:\n\n[machine.{name}.limits]\nbattery_ok = true\n\n"
                )
            } else {
                String::new()
            },
            if found.battery { " --on-battery" } else { "" }
        );
    }
    Ok(0)
}
/// Leaves some of a machine to whoever uses it.
pub fn share(cores: u32) -> u32 {
    (cores * 3 / 4).max(1)
}
pub fn guide(topic: &str) {
    print!(
        "{}",
        match topic {
            "setup" => include_str!("../skills/cfleet/SETUP.md"),
            _ => include_str!("../skills/cfleet/SKILL.md"),
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ssh_messages() {
        for (said, detail) in [
            (
                "ssh: Could not resolve hostname x: Name or service not known",
                "no machine has that name",
            ),
            (
                "Host key verification failed.",
                "ssh doesn't know its host key yet",
            ),
            (
                "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed.",
                "its host key is not the one ssh knows",
            ),
            (
                "me@x: Permission denied (publickey).",
                "it refused the login",
            ),
            (
                "ssh: connect to host x port 22: Connection refused",
                "it is on, but runs no SSH server",
            ),
            (
                "ssh: connect to host x port 22: Operation timed out",
                "it doesn't answer",
            ),
            ("something\nelse \n", "else"),
            ("", "the connection failed"),
        ] {
            assert_eq!(explain("x", said).detail, detail);
        }
    }
    #[test]
    fn names() {
        assert_eq!(name_for("me@Studio.local").as_deref(), Some("studio"));
        assert_eq!(name_for("build-box").as_deref(), Some("build-box"));
        assert_eq!(name_for("me@10.0.0.4"), None);
    }
}
