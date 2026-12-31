// Local, explicit, versioned installs. Running processes keep their executable.
use crate::*;
use std::os::unix::fs::{PermissionsExt, symlink};
#[derive(Args)]
pub struct Install {
    /// Installation root (defaults to ~/.local)
    #[arg(long)]
    prefix: Option<PathBuf>,
    /// Reactivate a previously installed build
    #[arg(long="use",conflicts_with_all=["back","uninstall"])]
    version: Option<String>,
    /// Undo the last activation
    #[arg(long, conflicts_with = "uninstall")]
    back: bool,
    /// Remove the managed launcher only, retaining builds and data
    #[arg(long)]
    uninstall: bool,
    /// Also write the bundled skill to a new directory
    #[arg(long, conflicts_with = "uninstall")]
    skill_dir: Option<PathBuf>,
}
fn root(prefix: Option<PathBuf>) -> Result<PathBuf> {
    match prefix {
        Some(path) => Ok(path.canonicalize()?),
        None => Ok(PathBuf::from(env::var_os("HOME").context("no HOME")?).join(".local")),
    }
}
/// Where an installed build keeps the workers that came with it.
pub fn workers(exe: &Path) -> Option<PathBuf> {
    let versions = exe.parent()?;
    (versions.file_name()? == "versions").then(|| {
        versions
            .with_file_name("workers")
            .join(exe.file_name().unwrap())
    })
}
fn managed(path: &Path, versions: &Path) -> Result<Option<String>> {
    if !path.is_symlink() {
        ensure!(
            !path.try_exists()?,
            "refusing to replace {}",
            path.display()
        );
        return Ok(None);
    }
    let target = fs::read_link(path)?;
    ensure!(
        target.parent() == Some(versions),
        "unmanaged symlink at {}",
        path.display()
    );
    let version = target
        .file_name()
        .and_then(|x| x.to_str())
        .context("unknown build")?;
    valid(version)?;
    Ok(Some(version.into()))
}
pub fn info(prefix: Option<PathBuf>, as_json: bool) -> Result<()> {
    let base = root(prefix)?;
    let versions = base.join("share/cfleet/versions");
    let mut builds = vec![];
    if versions.is_dir() {
        for entry in fs::read_dir(&versions)? {
            let e = entry?;
            if e.file_type()?.is_file() {
                builds.push(e.file_name().to_string_lossy().into_owned())
            }
        }
    }
    builds.sort();
    let active = managed(&base.join("bin/cfleet"), &versions).ok().flatten();
    if as_json {
        output(
            json!({"version":env!("CARGO_PKG_VERSION"),"active":active,"builds":builds}),
            true,
        )
    } else {
        println!("cfleet {}", env!("CARGO_PKG_VERSION"));
        for b in builds {
            println!(
                "{} {b}",
                if Some(&b) == active.as_ref() {
                    "*"
                } else {
                    " "
                }
            )
        }
    }
    Ok(())
}
pub fn apply(o: Install) -> Result<()> {
    if let Some(p) = &o.prefix {
        mkdir(p)?;
    }
    let base = root(o.prefix)?;
    let state = base.join("share/cfleet");
    let versions = state.join("versions");
    let bin = base.join("bin");
    let launcher = bin.join("cfleet");
    let history_path = state.join("activations.json");
    mkdir(&versions)?;
    mkdir(&bin)?;
    let mutex = fs::File::options()
        .create(true)
        .append(true)
        .open(state.join("install.lock"))?;
    mutex.lock()?;
    let current = managed(&launcher, &versions)?;
    if o.uninstall {
        if current.is_some() {
            fs::remove_file(launcher)?;
        }
        return Ok(());
    }
    let mut history: Vec<String> = if history_path.try_exists()? {
        serde_json::from_reader(fs::File::open(&history_path)?)?
    } else {
        vec![]
    };
    let rollback = o.back;
    let version = if o.back {
        history.pop().context("no previous activation")?
    } else if let Some(name) = o.version {
        name
    } else {
        let exe = env::current_exe()?;
        let digest = files::digest(&exe)?;
        let path = versions.join(&digest);
        if !path.try_exists()? {
            let temp = tempfile::NamedTempFile::new_in(&versions)?;
            fs::copy(&exe, temp.path())?;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            temp.persist_noclobber(&path)?;
        }
        let from = exe.canonicalize()?.with_file_name("workers");
        let to = workers(&path).unwrap();
        if from.is_dir() && !to.try_exists()? {
            mkdir(to.parent().unwrap())?;
            let temp = tempfile::tempdir_in(to.parent().unwrap())?;
            for name in [
                "linux-x86_64",
                "linux-aarch64",
                "macos-aarch64",
                "macos-x86_64",
            ] {
                let build = from.join(name).join("cfleet");
                if build.is_file() {
                    fs::create_dir(temp.path().join(name))?;
                    fs::copy(build, temp.path().join(name).join("cfleet"))?;
                }
            }
            fs::rename(temp.keep(), to)?;
        }
        digest
    };
    valid(&version)?;
    let target = versions.join(&version);
    ensure!(
        !target.is_symlink() && target.is_file() && files::digest(&target)? == version,
        "unknown or damaged build {version}"
    );
    if let Some(dir) = o.skill_dir {
        let skill = dir.join("cfleet");
        mkdir(&dir)?;
        fs::create_dir(&skill).context("skill must have a new directory")?;
        for (name, text) in [
            ("SKILL.md", include_str!("../skills/cfleet/SKILL.md")),
            ("SETUP.md", include_str!("../skills/cfleet/SETUP.md")),
        ] {
            fs::File::create_new(skill.join(name))?.write_all(text.as_bytes())?;
        }
    }
    if current.as_ref() != Some(&version) {
        if !rollback && let Some(old) = current {
            history.push(old)
        }
        let temp = tempfile::tempdir_in(&bin)?;
        let link = temp.path().join("cfleet");
        symlink(&target, &link)?;
        fs::rename(link, &launcher)?;
        save(&history_path, &history)?;
    }
    println!("{} -> {version}", launcher.display());
    let on_path = env::var_os("PATH").is_some_and(|p| {
        env::split_paths(&p).any(|d| d.canonicalize().ok() == bin.canonicalize().ok())
    });
    if !on_path {
        println!(
            "{} isn't in your PATH. Call cfleet by its full path, or add this line to ~/.zshrc or ~/.bashrc and open a new terminal:\n  export PATH=\"{}:$PATH\"",
            bin.display(),
            bin.display()
        );
    }
    Ok(())
}
