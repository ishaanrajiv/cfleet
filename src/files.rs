use crate::store::Store;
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
// Folders that hold what a build made, wherever they are in the tree.
const MADE: &[&str] = &[
    ".build",
    "build",
    "out",
    "__pycache__",
    ".swiftpm",
    ".cfleet",
];
// Whether an input may be sent. `made`: a target folder that Cargo made, rather
// than a source folder of that name.
fn permitted(rel: &Path, is_dir: bool, p: &Project, made: impl Fn() -> bool) -> bool {
    let Some(n) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if n == ".git"
        || (is_dir
            && (MADE.contains(&n) || n == "target" && (rel.components().count() == 1 || made())))
    {
        return false;
    }
    if secret(n) && !p.allow_private.iter().any(|a| rel.starts_with(a)) {
        eprintln!("cfleet: excluded private path {rel:?}. List it in allow_private to send it");
        return false;
    }
    !p.skip.iter().any(|s| skips(s, rel))
}
/// Whether `skip` keeps this path back: the path itself, or a folder it is in.
fn skips(skip: &str, rel: &Path) -> bool {
    let mut parts = rel.components();
    skip.trim_matches('/').split('/').all(|want| {
        parts
            .next()
            .is_some_and(|c| wild(want.as_bytes(), c.as_os_str().as_encoded_bytes()))
    })
}
/// One name of a path against one of `skip`: `*` is any text, `?` one character.
fn wild(want: &[u8], name: &[u8]) -> bool {
    match (want, name) {
        ([b'*', rest @ ..], _) => (0..=name.len()).any(|i| wild(rest, &name[i..])),
        // Not in the middle of a character.
        ([b'?', rest @ ..], [_, more @ ..]) => {
            let end = more.iter().take_while(|b| **b & 0xC0 == 0x80).count();
            wild(rest, &more[end..])
        }
        ([a, rest @ ..], [b, more @ ..]) => a == b && wild(rest, more),
        ([], []) => true,
        _ => false,
    }
}
fn copy_tree(
    from: &Path,
    to: &Path,
    p: &Project,
    paths: Option<&[String]>,
    store: &mut Store,
) -> Result<()> {
    for item in WalkDir::new(from)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || permitted(
                    e.path().strip_prefix(from).unwrap(),
                    e.file_type().is_dir(),
                    p,
                    || e.path().join("CACHEDIR.TAG").exists(),
                )
        })
    {
        let e = item?;
        let rel = e.path().strip_prefix(from)?;
        if paths.is_some_and(|v| !v.iter().any(|k| rel.starts_with(k))) {
            continue;
        }
        let target = to.join(rel);
        if e.file_type().is_dir() {
            mkdir(&target)?;
        } else if e.file_type().is_file() {
            mkdir(target.parent().unwrap())?;
            let id = store.working(rel, e.path())?;
            store.place(&id, rel, &target)?;
        } else if e.file_type().is_symlink() {
            place_link(rel, &fs::read_link(e.path())?, &target, store)?;
        }
    }
    Ok(())
}
fn place_link(rel: &Path, link: &Path, target: &Path, store: &mut Store) -> Result<()> {
    ensure!(
        safe_link(rel, link),
        "link leaves project: {}",
        rel.display()
    );
    mkdir(target.parent().unwrap())?;
    std::os::unix::fs::symlink(link, target)?;
    store.files.insert(rel.to_owned(), format!("link:{link:?}"));
    Ok(())
}
// The last commit, from a private index: it includes paths marked
// export-ignore and neither reads nor replaces the user's index. Only files
// that the store doesn't have yet are extracted.
fn copy_head(root: &Path, scratch: &Path, to: &Path, p: &Project, store: &mut Store) -> Result<()> {
    let index = scratch.join("index");
    let git = || {
        let mut c = Command::new("git");
        c.current_dir(root).env("GIT_INDEX_FILE", &index);
        c
    };
    let prefix = git().args(["rev-parse", "--show-prefix"]).output()?;
    ensure!(prefix.status.success(), "cannot locate project in Git");
    let tree = format!(
        "HEAD:{}",
        String::from_utf8(prefix.stdout)?.trim_end_matches(['/', '\n'])
    );
    ensure!(
        git().arg("read-tree").arg(tree).status()?.success(),
        "cannot read HEAD"
    );
    // The index starts at the project. Read it from the top of the repository,
    // where Git doesn't narrow it to the current folder.
    use std::os::unix::ffi::OsStrExt;
    let top = git().args(["rev-parse", "--show-toplevel"]).output()?;
    ensure!(top.status.success(), "cannot locate the repository");
    let top = PathBuf::from(std::ffi::OsStr::from_bytes(top.stdout.trim_ascii_end()));
    let listed = git().current_dir(&top).args(["ls-files", "-sz"]).output()?;
    ensure!(listed.status.success(), "cannot list HEAD");
    let mut entries = vec![];
    // Attributes decide how Git writes a file, so they are part of its version.
    let mut attributes = String::new();
    for row in listed.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = row.iter().position(|b| *b == b'\t').context("git index")?;
        let mut meta = std::str::from_utf8(&row[..tab])?.split(' ');
        let (mode, oid) = (meta.next().context("mode")?, meta.next().context("id")?);
        let rel = PathBuf::from(std::ffi::OsStr::from_bytes(&row[tab + 1..]));
        if rel.file_name().is_some_and(|n| n == ".gitattributes") {
            attributes.push_str(oid)
        }
        // A submodule has no content of its own here.
        if mode != "160000" {
            entries.push((rel, mode.to_owned(), oid.to_owned()))
        }
    }
    let attributes = hash(attributes.as_bytes());
    let mut verdicts = Map::<PathBuf, bool>::new();
    entries.retain(|(rel, _, _)| {
        let mut parts = rel.ancestors().collect::<Vec<_>>();
        parts.pop(); // the empty root
        parts.into_iter().rev().all(|part| {
            *verdicts
                .entry(part.to_owned())
                .or_insert_with(|| permitted(part, part != rel, p, || false))
        })
    });
    let stamp = |mode: &str, oid: &str| format!("{mode}:{oid}:{attributes}");
    let key = |rel: &Path| format!("c:{}", rel.display());
    let missing: Vec<_> = entries
        .iter()
        .filter(|(rel, mode, oid)| store.known(&key(rel), &stamp(mode, oid)).is_none())
        .map(|e| e.0.clone())
        .collect();
    let extracted = scratch.join("head");
    mkdir(&extracted)?;
    if !missing.is_empty() {
        let list = scratch.join("missing");
        let mut names = vec![];
        for rel in &missing {
            names.extend_from_slice(rel.as_os_str().as_bytes());
            names.push(0)
        }
        fs::write(&list, names)?;
        ensure!(
            git()
                .current_dir(&top)
                .args([
                    "checkout-index",
                    "-z",
                    "--stdin",
                    "--ignore-skip-worktree-bits"
                ])
                .arg(format!("--prefix={}/", extracted.display()))
                .stdin(fs::File::open(list)?)
                .status()?
                .success(),
            "cannot extract HEAD"
        );
    }
    for (rel, mode, oid) in &entries {
        let from = extracted.join(rel);
        let target = to.join(rel);
        if mode == "120000" {
            place_link(rel, &fs::read_link(from)?, &target, store)?;
            continue;
        }
        let id = match store.known(&key(rel), &stamp(mode, oid)) {
            Some(id) => id,
            None => {
                let id = store.add(&from)?;
                store.remember(key(rel), stamp(mode, oid), &id);
                id
            }
        };
        mkdir(target.parent().unwrap())?;
        store.place(&id, rel, &target)?;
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
/// Lays out a lane's inputs in a new folder. Returns what each path holds.
/// `own`: nobody but cfleet sees the folder, so its files may be links to the
/// kept copies. Whoever edits one would change what later jobs get.
pub fn snapshot(
    home: &Path,
    root: &Path,
    p: &Project,
    lane: &str,
    also: &[String],
    dest: &Path,
    own: bool,
) -> Result<Map<PathBuf, String>> {
    valid(lane)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(!parent.starts_with(root), "stage outside the source tree");
    ensure!(
        !dest.try_exists()?,
        "{} already exists. Delete it or name a new folder",
        dest.display()
    );
    let mut store = Store::open(home, root, own)?;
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
        let folder = Scratch::new(home)?;
        let scratch = folder.path().canonicalize()?;
        let mut base = Project {
            skip: p.skip.clone(),
            allow_private: p.allow_private.clone(),
            ..Default::default()
        };
        base.skip.extend(own.iter().cloned());
        copy_head(root, &scratch, tmp.path(), &base, &mut store)?;
        // Do not overlay a working file through a symlink from the commit.
        for name in &own {
            for a in Path::new(name).ancestors().skip(1) {
                ensure!(!tmp.path().join(a).is_symlink(), "linked lane ancestor")
            }
        }
        let working = Project {
            allow_private: p.allow_private.clone(),
            ..Default::default()
        };
        copy_tree(root, tmp.path(), &working, Some(&own), &mut store)?;
    } else {
        copy_tree(root, tmp.path(), p, None, &mut store)?
    }
    let files = store.finish()?;
    fs::rename(tmp.path(), dest)?;
    Ok(files)
}
const SSH: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3";
// A job makes about eight short calls. They share one connection, which the
// first call opens and which closes a minute after the last. The command itself
// has its own, so ending a transfer can't take it down.
fn socket(host: &str) -> Option<String> {
    let path = home()
        .ok()?
        .join(format!("cm-{}", &hash(host.as_bytes())[..12]));
    let path = path.to_str()?;
    // The system limits a socket's path, and ssh adds 17 characters to it.
    // rsync splits its remote shell at spaces, and ssh expands % and ~.
    (path.len() <= 84
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)))
    .then(|| path.to_owned())
}
fn shared(host: &str) -> String {
    match socket(host) {
        Some(path) => format!("{SSH} -o ControlMaster=no -o ControlPath={path}"),
        None => SSH.into(),
    }
}
fn ssh_with(options: &str, host: &str) -> Command {
    let mut c = Command::new("ssh");
    c.stdin(Stdio::null())
        .args(options.split(' ').skip(1))
        .arg(host);
    c
}
pub fn ssh(host: &str) -> Command {
    ssh_with(&shared(host), host)
}
/// Opens the shared connection if there is none.
pub fn ssh_open(host: &str) -> Command {
    match socket(host) {
        Some(path) => ssh_with(
            &format!("{SSH} -o ControlMaster=auto -o ControlPersist=60 -o ControlPath={path}"),
            host,
        ),
        None => ssh(host),
    }
}
pub fn ssh_alone(host: &str) -> Command {
    ssh_with(
        &format!("{SSH} -o ControlMaster=no -o ControlPath=none"),
        host,
    )
}
fn rsync() -> Result<Command> {
    let mut c = Command::new("rsync");
    c.env("PATH", worker::tool_path()?);
    Ok(c)
}
// Prefer an installed rsync 3 to the one that comes with macOS, which also works.
const REMOTE_RSYNC: &str = "PATH=/opt/homebrew/bin:/usr/local/bin:$PATH rsync";

/// Entries of `skip` that keep nothing back: misspelled, or not there.
/// Compares names exactly, as the snapshot does, whatever the file system does.
pub fn idle_skips(root: &Path, p: &Project) -> Vec<String> {
    fn there(dir: &Path, skip: &str) -> bool {
        let (part, rest) = skip
            .split_once('/')
            .map_or((skip, None), |(a, b)| (a, Some(b)));
        fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            wild(part.as_bytes(), e.file_name().as_encoded_bytes())
                && rest.is_none_or(|r| there(&e.path(), r))
        })
    }
    p.skip
        .iter()
        .filter(|s| !there(root, s.trim_matches('/')))
        .cloned()
        .collect()
}

/// `host`: the machine at the other end, if there is one. `mirror`: the lane
/// there, whose last inputs are kept. Unchanged files are linked to them, not sent.
pub fn sync(host: Option<&str>, from: &str, to: &str, mirror: Option<&str>) -> Result<u64> {
    let mut c = rsync()?;
    c.args(["-rlpt", "--safe-links", "--timeout=45"]);
    if let Some(host) = host {
        c.arg("-z")
            .arg("-e")
            .arg(shared(host))
            .arg(format!("--rsync-path={REMOTE_RSYNC}"));
    }
    if let Some(id) = mirror {
        valid(id)?;
        // Never write into the mirror itself: a previous holder may still be
        // active. No job sees these copies. A file's date comes from its
        // content, so size and date tell.
        c.arg("--stats")
            .arg(format!("--link-dest=../../inputs/{id}"));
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
    /// The checkout that asked. Older receipts don't say.
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// Which folder that was. Another one can have its name by now.
    #[serde(default)]
    pub root_id: Option<String>,
}
impl Receipt {
    /// The other checkout these results are for, unless that one is gone.
    fn elsewhere(&self, root: &Path) -> Option<&Path> {
        let asked = self.root.as_deref()?;
        let same = |dir: &Path| self.root_id.is_none() || self.root_id == identity(dir);
        if self.root_id.is_some() && same(root) {
            return None; // It was moved here.
        }
        (asked != root && asked.is_dir() && same(asked)).then_some(asked)
    }
    /// How it ended, as the machine noted. None: nothing is noted there.
    pub fn outcome(&self, home: &Path, machine: &Machine) -> Result<Option<worker::End>> {
        valid(&self.key)?;
        let bytes = if let Some(host) = &machine.ssh {
            let r = ssh(host)
                .arg(format!("cat .cache/cfleet/results/{}/end.json", self.key))
                .output()?;
            ensure!(r.status.code() != Some(255), "{} is offline", self.machine);
            if !r.status.success() {
                return Ok(None);
            }
            r.stdout
        } else {
            match fs::read(home.join("results").join(&self.key).join("end.json")) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                r => r?,
            }
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
    /// Writes it down and holds it. Whoever finds it free knows that the process
    /// which waited for these results is gone.
    pub fn hold(&self, home: &Path) -> Result<fs::File> {
        let path = self.path(home);
        mkdir(path.parent().unwrap())?;
        save(&path, self)?;
        let claim = fs::File::open(path)?;
        claim.lock()?;
        Ok(claim)
    }
    /// Keeps it out of later collections: nobody knows whether it ran.
    pub fn abandon(&self, home: &Path) -> Result<()> {
        let dir = home.join("unconfirmed");
        mkdir(&dir)?;
        Ok(fs::rename(self.path(home), dir.join(&self.key))?)
    }
    pub fn path(&self, home: &Path) -> PathBuf {
        home.join("pending").join(&self.key)
    }
    fn same(&self, root: &Path, id: Option<&str>) -> Result<()> {
        ensure!(
            id.is_none() || id == identity(root).as_deref(),
            "{} was moved or replaced meanwhile. The results wait for `cfleet fetch {}`",
            root.display(),
            self.lane
        );
        Ok(())
    }
    /// Only for the one that holds it. `id`: the folder that `root` has to be still.
    /// `late`: nobody waited for them, so what a later job has returned since stays.
    pub fn get(
        &self,
        home: &Path,
        pool: &Pool,
        root: &Path,
        id: Option<&str>,
        late: bool,
    ) -> Result<worker::End> {
        valid(&self.key)?;
        self.same(root, id)?;
        let m = pool
            .machine
            .get(&self.machine)
            .context("missing result host")?;
        let temp = Scratch::new(home)?;
        let base = if let Some(host) = &m.ssh {
            sync(
                Some(host),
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
            let dest = root.join("out").join(&self.lane);
            let unlinked = |rel: &Path| {
                ensure!(!root.join("out").is_symlink(), "refusing linked out/");
                ensure!(!dest.is_symlink(), "refusing symlinked output directory");
                for parent in rel.ancestors() {
                    ensure!(!dest.join(parent).is_symlink(), "linked result destination")
                }
                Ok(())
            };
            unlinked(Path::new(""))?;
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
            // First all of them beside their places, then each into its place. What
            // can go wrong mostly does before the first is replaced.
            let mut ready = vec![];
            let results = tree(&out)?;
            for rel in results.keys() {
                let marker = managed.join(hash(rel.as_os_str().as_encoded_bytes()));
                let file = dest.join(rel);
                unlinked(rel)?;
                let src = out.join(rel);
                ensure!(!src.is_symlink(), "linked result");
                mkdir(file.parent().unwrap())?;
                let tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                fs::copy(&src, tmp.path())?;
                let tmp = tmp.into_temp_path(); // There can be more than may be open.
                let version = digest(&tmp)?;
                let seen = version_of(&file);
                let newer = file.try_exists()?
                    && file
                        .metadata()?
                        .modified()?
                        .duration_since(UNIX_EPOCH)?
                        .as_millis()
                        > self.started as u128;
                if newer {
                    // The digest, and when the job began that it is from.
                    let marked = fs::read_to_string(&marker).unwrap_or_default();
                    let (known, from) = marked.split_once('\n').unwrap_or((&marked, "0"));
                    let current = digest(&file)?;
                    if current == known {
                        if late && from.parse().is_ok_and(|t: u64| t > self.started) {
                            continue;
                        }
                    } else if current != version {
                        return Err(edited(&file));
                    }
                }
                ready.push((tmp, version, rel, seen, marker));
            }
            // They are in the folder that has the name now. Should another take
            // the name after this, they are no longer found under it.
            self.same(root, id)?;
            for (tmp, version, rel, seen, marker) in ready {
                unlinked(rel)?;
                let file = dest.join(rel);
                if version_of(&file) != seen {
                    return Err(edited(&file));
                }
                tmp.persist(file)?;
                fs::write(marker, format!("{version}\n{}", self.started))?;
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
fn edited(file: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "newer local output {}; move it aside before fetching",
        file.display()
    )
}
/// Changes with every edit, also one that puts another file in its place. Not
/// with the number of its names: another result can be a hard link to it.
fn version_of(file: &Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.symlink_metadata().ok()?;
    Some((m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}
pub fn fetch(home: &Path, pool: &Pool, root: &Path, project: &str, lane: &str) -> Result<()> {
    valid(lane)?;
    let dir = home.join("pending");
    mkdir(&dir)?;
    let id = identity(root);
    let mut n = 0;
    let mut others = vec![];
    let mut found = vec![];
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
        let Ok(file) = fs::File::open(&path) else {
            continue; // Its job just ended
        };
        let r: Receipt = match serde_json::from_reader(file) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("cfleet: {} is damaged ({e})", path.display());
                continue;
            }
        };
        if r.project == project && r.lane == lane {
            if let Some(other) = r.elsewhere(root) {
                others.push(other.display().to_string());
                continue;
            }
            found.push(r);
        }
    }
    found.sort_by_key(|r| r.started);
    let mut unfinished = vec![];
    let mut failed = vec![];
    for r in found {
        let Ok(claim) = fs::File::open(r.path(home)) else {
            continue; // Collected just now
        };
        if claim.try_lock().is_err() {
            unfinished.push(format!("{}: still running, or being collected", r.key));
            continue;
        }
        if !r.path(home).exists() {
            continue;
        }
        // One that can't be had keeps none of the others.
        let known = pool.machine.get(&r.machine);
        let end = known
            .context("the machine is no longer in machines.toml")
            .and_then(|m| r.outcome(home, m))
            .and_then(|end| {
                end.is_some()
                    .then(|| r.get(home, pool, root, id.as_deref(), true))
                    .transpose()
            });
        let end = match end {
            Ok(end) => end,
            Err(e) => {
                failed.push(format!("{}: {e:#}", r.key));
                continue;
            }
        };
        let Some(end) = end else {
            // Its caller is gone. The machine ends the job soon after that, and
            // may still be busy with it.
            if now().saturating_sub(r.started) > 86_400_000 {
                r.abandon(home)?
            }
            unfinished.push(format!("{}: no result on {}", r.key, r.machine));
            continue;
        };
        println!("{}: {} ({})", r.key, end.how, end.code);
        n += 1;
    }
    for line in &unfinished {
        eprintln!("cfleet: {line}")
    }
    ensure!(failed.is_empty(), "{}", failed.join("\n"));
    others.sort_unstable();
    others.dedup();
    ensure!(
        n > 0 || !unfinished.is_empty() || others.is_empty(),
        "the pending results of {project}/{lane} belong to another checkout. Fetch them in {}",
        others.join(" or ")
    );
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
/// The rule for rsync that protects a path, or with `below` a folder and all in
/// it. `wild`: `*` and `?` mean what they do in `skip`, where `*` stays within a
/// name however many there are.
fn protect(path: &str, wild: bool, below: bool) -> String {
    // Only in a pattern does rsync take a backslash for more than itself.
    let pattern = below || path.contains(['*', '?', '[']);
    let mut rule = String::from("--filter=P /");
    let mut star = false;
    for c in path.chars() {
        let again = star && c == '*';
        star = wild && c == '*';
        if again && wild {
            continue;
        }
        if c == '[' || c == '\\' && pattern || "*?".contains(c) && !wild {
            rule.push('\\')
        }
        rule.push(c)
    }
    if below {
        rule.push_str("/***")
    }
    rule
}
/// The paths in a folder that `skip` names.
fn matching(dir: &Path, skip: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    for want in skip.split('/') {
        let mut next = vec![];
        for path in &found {
            for e in fs::read_dir(dir.join(path)).into_iter().flatten().flatten() {
                if let Ok(name) = e.file_name().into_string()
                    && wild(want.as_bytes(), name.as_bytes())
                {
                    let sep = if path.is_empty() { "" } else { "/" };
                    next.push(format!("{path}{sep}{name}"));
                }
            }
        }
        found = next;
    }
    found
}
/// Makes the mirror match the inputs. `keep`: paths of the project that are never
/// sent, so what the machine has there is its own.
pub fn apply(from: &Path, to: &Path, seed: Option<&str>, keep: &[String]) -> Result<()> {
    // Compares what the files hold, and leaves their dates out. One that changed
    // gets the time of now, so Cargo and Make see that it is newer than their
    // last build. One that didn't isn't touched, and isn't built again.
    let mut c = rsync()?;
    c.args(["-rlp", "--checksum", "--safe-links", "--delete"]);
    // "P" keeps a folder from being deleted, wherever it is, and hides nothing.
    for name in MADE {
        c.arg(format!("--filter=P {name}/***"));
    }
    c.arg("--filter=P /target/***");
    for item in WalkDir::new(to).into_iter().filter_entry(|e| {
        e.file_type().is_dir()
            && (e.depth() == 0 || !MADE.iter().any(|n| e.file_name().to_str() == Some(n)))
    }) {
        let e = item?;
        if e.file_name() == "target" && e.path().join("CACHEDIR.TAG").exists() {
            let rel = e.path().strip_prefix(to)?.to_string_lossy();
            c.arg(protect(&rel, false, true));
        }
    }
    let mut room = 100_000; // A command line holds only so much.
    for path in keep.iter().map(|s| s.trim_matches('/')) {
        if path.is_empty() {
            continue;
        }
        c.arg(protect(path, true, false))
            .arg(protect(path, true, true));
        // For rsync `?` is one byte.
        if path.contains('?') {
            let mut names = matching(to, path);
            names.retain(|n| !n.is_ascii());
            let size: usize = names.iter().map(|n| n.len() + 20).sum();
            if size <= room {
                room -= size;
            } else {
                // Rather keep too much.
                names.clear();
                let path = path.replace('?', "*");
                c.arg(protect(&path, true, false))
                    .arg(protect(&path, true, true));
            }
            for name in names {
                c.arg(protect(&name, false, false))
                    .arg(protect(&name, false, true));
            }
        }
    }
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
/// Keeps what was sent, for the next transfer to compare with.
pub fn retain(base: &Path, incoming: &Path, mirror: &str) -> Result<()> {
    let inputs = base.join("inputs");
    mkdir(&inputs)?;
    let kept = inputs.join(mirror);
    if kept.exists() {
        fs::remove_dir_all(&kept)?;
    }
    fs::rename(incoming, kept)?;
    Ok(())
}

/// A caller's own folder in the state directory, locked for as long as it is
/// in use. One that was killed can't delete it, so the next caller does.
pub struct Scratch {
    dir: tempfile::TempDir,
    _lock: fs::File,
}
impl Scratch {
    pub fn new(home: &Path) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix(SCRATCH).tempdir_in(home)?;
        let lock = fs::File::open(dir.path())?;
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}
const SCRATCH: &str = "scratch-";
/// Deletes the folders of callers that are gone. Up to 0.1.2 they were named
/// .tmp and had no lock, so those go by their age.
pub fn sweep_scratch(home: &Path) {
    for e in fs::read_dir(home).into_iter().flatten().flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        // A new folder isn't locked for a moment.
        // Of a caller that was killed before it was in the queue.
        if name.starts_with("live-") {
            if older(&e, 600)
                && let Ok(lock) = fs::File::open(e.path())
                && lock.try_lock().is_ok()
            {
                let _ = fs::remove_file(e.path());
            }
            continue;
        }
        let least = if name.starts_with(SCRATCH) {
            60
        } else if name.starts_with(".tmp") {
            2 * 86400
        } else {
            continue;
        };
        if !e.file_type().is_ok_and(|t| t.is_dir()) || !older(&e, least) {
            continue;
        }
        if let Ok(lock) = fs::File::open(e.path())
            && lock.try_lock().is_ok()
        {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}
fn older(e: &fs::DirEntry, seconds: u64) -> bool {
    e.metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > seconds))
}

/// What callers that are gone left behind: uploads of a day ago, results of a week ago.
pub fn sweep(base: &Path) {
    for (name, days) in [("incoming", 1), ("results", 7)] {
        for e in fs::read_dir(base.join(name))
            .into_iter()
            .flatten()
            .flatten()
        {
            if older(&e, days * 86400) && e.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
}

/// What a file takes on the disk. Its length can be far more: the index files of
/// Xcode's compile cache are sparse, and say 37 GB where they take a few MB.
fn on_disk(m: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.blocks() * 512
}

/// What tells this folder from another that has its name later. None where the
/// file system doesn't keep when a folder was made.
pub fn identity(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = dir.symlink_metadata().ok().filter(|m| m.is_dir())?;
    let made = m.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}:{}:{}", m.dev(), m.ino(), made.as_nanos()))
}
/// The lock of a folder that jobs run in, however it was named.
pub fn folder_lock(base: &Path, dir: &Path) -> Result<String> {
    let real = match dir.canonicalize() {
        Ok(real) => real,
        // The lane is new.
        Err(_) => dir
            .parent()
            .context("no parent")?
            .canonicalize()?
            .join(dir.file_name().context("no name")?),
    };
    if let Ok(own) = base.join("mirrors").canonicalize()
        && let Ok(rest) = real.strip_prefix(own)
        && let Some(lane) = rest.iter().next().and_then(|n| n.to_str())
    {
        return Ok(lane.to_owned());
    }
    let user = PathBuf::from(env::var_os("HOME").context("no HOME")?).canonicalize()?;
    let name = real.strip_prefix(&user).unwrap_or(&real);
    Ok(hash(name.as_os_str().as_encoded_bytes()))
}

// Only private mirrors with a usage marker are eligible. Never evict receipts,
// results, or directories a user supplied to the low-level queue.
pub fn prune(
    base: &Path,
    keep: &str,
    elsewhere: Option<&Path>,
    budget: u64,
    min_disk_gb: u64,
) -> Result<()> {
    let marks = base.join("usage");
    mkdir(&marks)?;
    // The mark says where the lane is, if it isn't under mirrors/, and which
    // folder that was. The user may have put another in its place since.
    let mut place = vec![];
    if let Some(dir) = elsewhere {
        place.extend(dir.as_os_str().as_encoded_bytes());
        place.push(b'\n');
        place.extend(identity(dir).unwrap_or_default().bytes())
    }
    // At once, or one cut short would name another folder.
    let mut mark = tempfile::NamedTempFile::new_in(&marks)?;
    mark.write_all(&place)?;
    mark.persist(marks.join(keep))?;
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
        let Ok(place) = fs::read_to_string(item.path()) else {
            continue;
        };
        let used = item.metadata()?.modified()?;
        let (dir, made) = match place.split_once('\n') {
            Some((dir, made)) => (PathBuf::from(dir), Some(made.to_owned())),
            None if place.is_empty() => (base.join("mirrors").join(&name), None),
            // Up to 0.5 a mark had no more than the place. Which folder that was
            // is known once the lane is used again.
            None => continue,
        };
        if dir.is_symlink() || !dir.is_dir() || made.is_some() && made != identity(&dir) {
            continue;
        }
        let inputs = base.join("inputs").join(&name);
        let size = WalkDir::new(&dir)
            .into_iter()
            .chain(WalkDir::new(&inputs))
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| on_disk(&m))
            .sum::<u64>();
        total += size;
        if name != keep {
            entries.push((used, name, dir, made, inputs, size));
        }
    }
    entries.sort_unstable();
    for (_, name, dir, made, inputs, size) in entries {
        // No answer is no reason to delete anything.
        let full = || min_disk_gb > 0 && limits::free_gb().is_some_and(|n| n < min_disk_gb);
        if (budget == 0 || total <= budget) && !full() {
            break;
        }
        let lock = fs::File::options()
            .append(true)
            .create(true)
            .open(base.join("locks").join(folder_lock(base, &dir)?))?;
        if lock.try_lock().is_err() {
            continue;
        }
        // Until the lock was ours, anyone could still change it.
        if made.is_some() && made != identity(&dir) {
            continue;
        }
        if dir.is_dir() {
            fs::remove_dir_all(dir)?;
        }
        let _ = fs::remove_dir_all(inputs);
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
        let mut c = rsync()?;
        c.args(["-rt", "--timeout=45", "--ignore-existing", "-e"])
            .arg(shared(host));
        exclude_private(&mut c);
        if receive {
            c.arg(format!("--rsync-path={REMOTE_RSYNC}"))
                .arg(there)
                .arg(here);
        } else {
            c.arg(format!(
                "--rsync-path=mkdir -p ./{relative} && {REMOTE_RSYNC}"
            ))
            .arg(here)
            .arg(there);
        }
        transfer::run(&c)?;
    }
    Ok(())
}
