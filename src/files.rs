use crate::*;
use sha2::{Digest, Sha256};
use std::{os::unix::fs::PermissionsExt, process::Stdio};
use walkdir::WalkDir;
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn hash(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}
pub fn digest(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}
pub fn tree(dir: &Path) -> Result<Map<PathBuf, String>> {
    let mut map = Map::new();
    if !dir.try_exists()? {
        return Ok(map);
    }
    ensure!(!dir.is_symlink(), "refusing linked tree {}", dir.display());
    for item in WalkDir::new(dir).follow_links(false) {
        let e = item?;
        let rel = e.path().strip_prefix(dir)?.to_path_buf();
        if e.file_type().is_file() {
            map.insert(
                rel,
                format!(
                    "{}:{}",
                    e.metadata()?.permissions().mode() & 0o111,
                    digest(e.path())?
                ),
            );
        } else if e.file_type().is_symlink() {
            map.insert(rel, format!("link:{:?}", fs::read_link(e.path())?));
        }
    }
    Ok(map)
}
const PRIVATE_NAMES: &[&str] = &[
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".ssh",
    ".aws",
    ".gnupg",
    "credentials",
    "id_rsa",
    "id_ed25519",
    "id_dsa",
    "id_ecdsa",
    "machines.toml",
];
const PRIVATE_EXTENSIONS: &[&str] = &[
    ".key",
    ".pem",
    ".p8",
    ".p12",
    ".pfx",
    ".mobileprovision",
    ".provisionprofile",
    ".keychain",
    ".keychain-db",
];
fn secret(n: &str) -> bool {
    let s = n.to_ascii_lowercase();
    s == ".env"
        || s.starts_with(".env.")
        || PRIVATE_NAMES.contains(&s.as_str())
        || PRIVATE_EXTENSIONS.iter().any(|ext| s.ends_with(ext))
}
// rsync patterns are case-sensitive even when the sender's filesystem isn't.
fn exclude_private(c: &mut Command) {
    let insensitive = |s: &str| {
        s.chars()
            .map(|ch| {
                if ch.is_ascii_lowercase() {
                    format!("[{ch}{}]", ch.to_ascii_uppercase())
                } else {
                    ch.to_string()
                }
            })
            .collect::<String>()
    };
    c.arg("--exclude=.*");
    for name in PRIVATE_NAMES {
        c.arg(format!("--exclude={}", insensitive(name)));
    }
    for ext in PRIVATE_EXTENSIONS {
        c.arg(format!("--exclude=*{}", insensitive(ext)));
    }
}
fn allowed(e: &walkdir::DirEntry, p: &Project, base: &Path) -> bool {
    if e.depth() == 0 {
        return true;
    }
    let Some(n) = e.file_name().to_str() else {
        return false;
    };
    let rel = e.path().strip_prefix(base).unwrap();
    if n == ".git"
        || (e.file_type().is_dir()
            && matches!(
                n,
                ".build" | "build" | "out" | "target" | "__pycache__" | ".swiftpm" | ".cfleet"
            ))
    {
        return false;
    }
    if secret(n) {
        eprintln!("cfleet: excluded private path {:?}", rel);
        return false;
    }
    !p.skip.iter().any(|s| rel.starts_with(s))
}
fn copy_tree(from: &Path, to: &Path, p: &Project, paths: Option<&[String]>) -> Result<()> {
    for item in WalkDir::new(from)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| allowed(e, p, from))
    {
        let e = item?;
        let rel = e.path().strip_prefix(from)?;
        if paths.is_some_and(|v| !v.iter().any(|k| rel.starts_with(k))) {
            continue;
        }
        let target = to.join(rel);
        if e.file_type().is_dir() {
            mkdir(&target)?;
            continue;
        }
        mkdir(target.parent().unwrap())?;
        if e.file_type().is_file() {
            fs::copy(e.path(), target)?;
        } else if e.file_type().is_symlink() {
            let link = fs::read_link(e.path())?;
            ensure!(
                safe_link(rel, &link),
                "link leaves project: {}",
                rel.display()
            );
            std::os::unix::fs::symlink(link, target)?;
        }
    }
    Ok(())
}
fn safe_link(rel: &Path, link: &Path) -> bool {
    use std::path::Component::*;
    let mut depth = rel.components().count().saturating_sub(1);
    for c in link.components() {
        match c {
            Normal(_) => depth += 1,
            CurDir => (),
            ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}
pub fn snapshot(root: &Path, p: &Project, lane: &str, also: &[String], dest: &Path) -> Result<()> {
    valid(lane)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(!parent.starts_with(root), "stage outside the source tree");
    ensure!(!dest.try_exists()?, "destination must be new");
    let tmp = tempfile::tempdir_in(&parent)?;
    if let Some(paths) = p.lanes.get(lane) {
        // A declared empty lane always means HEAD, even with --also.
        let also = if paths.is_empty() { &[] } else { also };
        let own: Vec<_> = paths.iter().chain(also).cloned().collect();
        for path in &own {
            ensure!(
                !path.is_empty()
                    && Path::new(path)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "invalid lane path {path:?}"
            );
        }
        let git = tempfile::tempdir_in(&parent)?;
        // A private index includes paths marked export-ignore without
        // reading or replacing the user's index. Restrict it to the project.
        let index = tempfile::tempdir_in(&parent)?;
        let run_git = || {
            let mut c = Command::new("git");
            c.current_dir(root)
                .env("GIT_INDEX_FILE", index.path().join("index"));
            c
        };
        let prefix = run_git().args(["rev-parse", "--show-prefix"]).output()?;
        ensure!(prefix.status.success(), "cannot locate project in Git");
        let tree = format!(
            "HEAD:{}",
            String::from_utf8(prefix.stdout)?.trim_end_matches(['/', '\n'])
        );
        ensure!(
            run_git().arg("read-tree").arg(tree).status()?.success(),
            "cannot read HEAD"
        );
        ensure!(
            run_git()
                .args(["checkout-index", "--all", "--ignore-skip-worktree-bits"])
                .arg(format!("--prefix={}/", git.path().display()))
                .status()?
                .success(),
            "cannot extract HEAD"
        );
        let mut base = Project {
            skip: p.skip.clone(),
            ..Default::default()
        };
        base.skip.extend(own.iter().cloned());
        copy_tree(git.path(), tmp.path(), &base, None)?;
        // Do not overlay a working file through a symlink from the commit.
        for name in &own {
            for a in Path::new(name).ancestors().skip(1) {
                ensure!(!tmp.path().join(a).is_symlink(), "linked lane ancestor")
            }
        }
        copy_tree(root, tmp.path(), &Project::default(), Some(&own))?;
    } else {
        copy_tree(root, tmp.path(), p, None)?
    }
    for entry in WalkDir::new(tmp.path()) {
        let e = entry?;
        if e.file_type().is_file() {
            let hex = digest(e.path())?;
            // Identical source files keep the same mtime across checkouts.
            // rsync still verifies contents rather than trusting mtimes.
            let seconds = 1_500_000_000 + u64::from_str_radix(&hex[..12], 16)? % 200_000_000;
            fs::File::open(e.path())?.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))?;
        }
    }
    fs::rename(tmp.path(), dest)?;
    Ok(())
}
pub const SSH: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3";
pub fn ssh(host: &str) -> Command {
    let mut c = Command::new("ssh");
    c.stdin(Stdio::null())
        .args(SSH.split_whitespace().skip(1))
        .arg(host);
    c
}
pub fn sync(from: &str, to: &str, mirror: Option<&str>) -> Result<u64> {
    let mut c = Command::new("rsync");
    c.args(["-rlptc", "--safe-links", "--timeout=45", "-e", SSH]);
    if let Some(id) = mirror {
        valid(id)?;
        // Only use a previous mirror as a basis for matching bytes. Never
        // write into it while the previous holder may still be active.
        c.arg("--stats")
            .arg(format!("--copy-dest=../../mirrors/{id}"));
        c.args([
            "--delete",
            "--exclude=/.build/",
            "--exclude=/target/",
            "--exclude=/build/",
            "--exclude=/out/",
        ]);
    }
    c.arg("--").arg(from).arg(to);
    transfer::run(&c)
}
#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub project: String,
    pub lane: String,
    pub machine: String,
    pub key: String,
    pub started: u64,
}
impl Receipt {
    pub fn outcome(&self, home: &Path, machine: &Machine) -> Option<worker::End> {
        valid(&self.key).ok()?;
        let bytes = if let Some(host) = &machine.ssh {
            let r = ssh(host)
                .arg(format!("cat .cache/cfleet/results/{}/end.json", self.key))
                .output()
                .ok()?;
            if !r.status.success() {
                return None;
            }
            r.stdout
        } else {
            fs::read(home.join("results").join(&self.key).join("end.json")).ok()?
        };
        serde_json::from_slice(&bytes).ok()
    }
    pub fn path(&self, home: &Path) -> PathBuf {
        home.join("pending").join(&self.key)
    }
    pub fn get(&self, home: &Path, pool: &Pool, root: &Path) -> Result<worker::End> {
        valid(&self.key)?;
        let claim = fs::File::open(self.path(home))?;
        claim
            .try_lock()
            .context("another process is collecting these results")?;
        let m = pool
            .machine
            .get(&self.machine)
            .context("missing result host")?;
        let temp = tempfile::tempdir_in(home)?;
        let base = if let Some(host) = &m.ssh {
            sync(
                &format!("{host}:.cache/cfleet/results/{}/", self.key),
                temp.path().to_str().context("path")?,
                None,
            )?;
            temp.path().to_owned()
        } else {
            home.join("results").join(&self.key)
        };
        let end: worker::End = serde_json::from_reader(fs::File::open(base.join("end.json"))?)?;
        let out = base.join("out");
        if out.is_dir() {
            valid(&self.lane)?;
            ensure!(!root.join("out").is_symlink(), "refusing linked out/");
            let dest = root.join("out").join(&self.lane);
            ensure!(!dest.is_symlink(), "refusing symlinked output directory");
            mkdir(&dest)?;
            let managed = home
                .join("returned")
                .join(hash(dest.as_os_str().as_encoded_bytes()));
            mkdir(&managed)?;
            let lock = fs::File::options()
                .append(true)
                .create(true)
                .open(managed.join("mutex"))?;
            lock.lock()?;
            for rel in tree(&out)?.keys() {
                let marker = managed.join(hash(rel.as_os_str().as_encoded_bytes()));
                let file = dest.join(rel);
                for parent in rel.ancestors() {
                    ensure!(!dest.join(parent).is_symlink(), "linked result destination")
                }
                let src = out.join(rel);
                ensure!(!src.is_symlink(), "linked result");
                if file.try_exists()?
                    && file
                        .metadata()?
                        .modified()?
                        .duration_since(UNIX_EPOCH)?
                        .as_millis()
                        > self.started as u128
                    && digest(&file)? != digest(&src)?
                    && fs::read_to_string(&marker).ok().as_ref() != Some(&digest(&file)?)
                {
                    bail!(
                        "newer local output {}; move it aside before fetching",
                        file.display()
                    );
                }
                mkdir(file.parent().unwrap())?;
                let tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                fs::copy(src, tmp.path())?;
                let version = digest(tmp.path())?;
                tmp.persist(file)?;
                fs::write(marker, version)?;
            }
        }
        fs::remove_file(self.path(home))?;
        if let Some(host) = &m.ssh {
            let _ = ssh(host)
                .arg(format!("rm -rf .cache/cfleet/results/{}", self.key))
                .status();
        } else {
            let _ = fs::remove_dir_all(base);
        }
        Ok(end)
    }
}
pub fn fetch(home: &Path, pool: &Pool, root: &Path, project: &str, lane: &str) -> Result<()> {
    valid(lane)?;
    let dir = home.join("pending");
    mkdir(&dir)?;
    let mut n = 0;
    for item in fs::read_dir(dir)? {
        let path = item?.path();
        if path
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b".")
        {
            continue;
        }
        let r: Receipt = serde_json::from_reader(fs::File::open(path)?)?;
        if r.project == project && r.lane == lane {
            let end = r.get(home, pool, root)?;
            println!("{}: {} ({})", r.key, end.how, end.code);
            n += 1;
        }
    }
    ensure!(n > 0, "no pending results for {project}/{lane}");
    Ok(())
}

pub fn safe_folder(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.split('/').all(|s| !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
        "expected a relative cache directory"
    );
    Ok(())
}
pub fn seed(mirrors: &Path, dir: &Path, prefix: &str, seed: &str) -> Result<()> {
    safe_folder(seed)?;
    let dest = dir.join(seed);
    if dest.exists() {
        return Ok(());
    }
    let candidate = fs::read_dir(mirrors)?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix) && e.path() != dir)
        .map(|e| e.path().join(seed))
        .filter(|p| p.is_dir() && !p.is_symlink())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    if let Some(src) = candidate {
        mkdir(dest.parent().unwrap())?;
        let mut c = Command::new("cp");
        if cfg!(target_os = "macos") {
            c.arg("-cRp");
        } else {
            c.args(["-Rp", "--reflink=auto"]);
        }
        ensure!(c.arg(src).arg(dest).status()?.success(), "seed failed");
    }
    Ok(())
}
pub fn apply(from: &Path, to: &Path, seed: Option<&str>) -> Result<()> {
    let mut c = Command::new("rsync");
    c.args([
        "-rlptc",
        "--safe-links",
        "--delete",
        "--exclude=/.build/",
        "--exclude=/target/",
        "--exclude=/build/",
        "--exclude=/out/",
    ]);
    if let Some(s) = seed {
        safe_folder(s)?;
        c.arg(format!("--filter=P /{s}/***"));
    }
    ensure!(
        c.arg("--")
            .arg(format!("{}/", from.display()))
            .arg(to)
            .status()?
            .success(),
        "mirror update failed"
    );
    Ok(())
}

// Only private mirrors with a usage marker are eligible. Never evict receipts,
// results, or directories a user supplied to the low-level queue.
pub fn prune(base: &Path, keep: &str, budget: u64, min_disk_gb: u64) -> Result<()> {
    let marks = base.join("usage");
    mkdir(&marks)?;
    fs::write(marks.join(keep), [])?;
    if budget == 0 && min_disk_gb == 0 {
        return Ok(());
    }
    let mut entries = vec![];
    let mut total = 0;
    for item in fs::read_dir(&marks)? {
        let item = item?;
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.len() != 41 || !name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            continue;
        }
        let dir = base.join("mirrors").join(&name);
        if dir.is_symlink() || !dir.is_dir() {
            continue;
        }
        let size = WalkDir::new(&dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum::<u64>();
        total += size;
        if name != keep {
            entries.push((item.metadata()?.modified()?, name, dir, size));
        }
    }
    entries.sort_unstable();
    for (_, name, dir, size) in entries {
        if (budget == 0 || total <= budget)
            && (min_disk_gb == 0
                || limits::Reading::observe(&limits::Limits {
                    min_disk_gb,
                    ..Default::default()
                })
                .disk
                    >= min_disk_gb)
        {
            break;
        }
        let lock = fs::File::options()
            .append(true)
            .create(true)
            .open(base.join("locks").join(&name))?;
        if lock.try_lock().is_err() {
            continue;
        }
        if dir.is_dir() {
            fs::remove_dir_all(dir)?;
        }
        let _ = fs::remove_file(marks.join(name));
        total = total.saturating_sub(size);
    }
    Ok(())
}

// Immutable assets are opt-in at both ends. A project cannot grant itself
// permission to read arbitrary folders from an SSH account.
pub fn assets(home: &Path, p: &Project, m: &Machine, receive: bool) -> Result<()> {
    let Some(host) = m.ssh.as_deref() else {
        return Ok(());
    };
    if receive == m.leaves {
        return Ok(());
    }
    for path in &p.shared {
        if !m.shared.contains(path) {
            continue;
        }
        let relative = path.strip_prefix("~/").unwrap_or(path);
        safe_folder(relative)?;
        ensure!(!relative.split('/').any(secret), "private asset path");
        let local = home
            .join("shared")
            .join(&p.name)
            .join(hash(relative.as_bytes()));
        mkdir(&local)?;
        let here = format!("{}/", local.display());
        let there = format!("{host}:{relative}/");
        let mut c = Command::new("rsync");
        c.args(["-rt", "--timeout=45", "--ignore-existing", "-e", SSH]);
        exclude_private(&mut c);
        if receive {
            c.arg(there).arg(here);
        } else {
            c.arg(format!("--rsync-path=mkdir -p ./{relative} && rsync"))
                .arg(here)
                .arg(there);
        }
        transfer::run(&c)?;
    }
    Ok(())
}
