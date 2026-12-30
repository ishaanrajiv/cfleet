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
fn secret(n: &str) -> bool {
    let s = n.to_ascii_lowercase();
    s == ".env"
        || s.starts_with(".env.")
        || matches!(
            s.as_str(),
            ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | "credentials"
                | "id_rsa"
                | "id_ed25519"
                | "id_dsa"
                | "id_ecdsa"
                | "machines.toml"
        )
        || [
            ".key",
            ".pem",
            ".p8",
            ".p12",
            ".pfx",
            ".mobileprovision",
            ".provisionprofile",
            ".keychain",
            ".keychain-db",
        ]
        .iter()
        .any(|ext| s.ends_with(ext))
}
fn allowed(e: &walkdir::DirEntry, p: &Project, base: &Path) -> bool {
    if e.depth() == 0 {
        return true;
    }
    let Some(n) = e.file_name().to_str() else {
        return false;
    };
    !matches!(
        n,
        ".git" | ".build" | "build" | "out" | "target" | "__pycache__" | ".swiftpm" | ".cfleet"
    ) && !secret(n)
        && !p
            .skip
            .iter()
            .any(|s| e.path().strip_prefix(base).unwrap().starts_with(s))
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
        let mut archive = Command::new("git")
            .current_dir(root)
            .args(["archive", "HEAD"])
            .stdout(Stdio::piped())
            .spawn()?;
        let tar = Command::new("tar")
            .args(["-xf", "-"])
            .current_dir(git.path())
            .stdin(archive.stdout.take().unwrap())
            .status();
        ensure!(
            archive.wait()?.success() && tar?.success(),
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
        copy_tree(root, tmp.path(), p, Some(&own))?;
    } else {
        copy_tree(root, tmp.path(), p, None)?
    }
    fs::rename(tmp.path(), dest)?;
    Ok(())
}
pub const SSH: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3";
pub fn ssh(host: &str) -> Command {
    let mut c = Command::new("ssh");
    c.args(SSH.split_whitespace().skip(1)).arg(host);
    c
}
pub fn sync(from: &str, to: &str, mirror: bool) -> Result<()> {
    let mut c = Command::new("rsync");
    c.args(["-rlptc", "--safe-links", "--timeout=45", "-e", SSH]);
    if mirror {
        c.args([
            "--delete",
            "--exclude=/.build/",
            "--exclude=/target/",
            "--exclude=/build/",
            "--exclude=/out/",
        ]);
    }
    ensure!(
        c.arg("--").arg(from).arg(to).status()?.success(),
        "rsync failed"
    );
    Ok(())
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
    pub fn path(&self, home: &Path) -> PathBuf {
        home.join("pending").join(&self.key)
    }
    pub fn get(&self, home: &Path, pool: &Pool, root: &Path) -> Result<worker::End> {
        valid(&self.key)?;
        let m = pool
            .machine
            .get(&self.machine)
            .context("missing result host")?;
        let temp = tempfile::tempdir_in(home)?;
        let base = if let Some(host) = &m.ssh {
            sync(
                &format!("{host}:.cache/cfleet/results/{}/", self.key),
                temp.path().to_str().context("path")?,
                false,
            )?;
            temp.path().to_owned()
        } else {
            home.join("results").join(&self.key)
        };
        let end: worker::End = serde_json::from_reader(fs::File::open(base.join("end.json"))?)?;
        let out = base.join("out");
        if out.is_dir() {
            let dest = root.join("out");
            ensure!(!dest.is_symlink(), "refusing symlinked output directory");
            mkdir(&dest)?;
            for rel in tree(&out)?.keys() {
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
                {
                    bail!(
                        "newer local output {}; move it aside before fetching",
                        file.display()
                    );
                }
                mkdir(file.parent().unwrap())?;
                let tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                fs::copy(src, tmp.path())?;
                tmp.persist(file)?;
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
