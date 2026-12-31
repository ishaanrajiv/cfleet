// One copy of each distinct input file, shared by every snapshot. A snapshot
// is hard links into it, so an unchanged tree is neither read nor copied again.
// Stored files are only ever replaced, never written in place.
use crate::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const KEEP: Duration = Duration::from_secs(14 * 86400);

pub struct Store {
    dir: PathBuf,
    index: PathBuf,
    seen: Map<String, (String, String)>,
    changed: bool,
    link: bool,
    pub files: Map<PathBuf, String>,
}
impl Store {
    /// `link`: whether snapshots stay below the state folder. A folder handed
    /// to the user gets copies, which they may edit.
    pub fn open(home: &Path, root: &Path, link: bool) -> Result<Self> {
        let dir = home.join("blobs");
        let indexes = home.join("seen");
        mkdir(&dir)?;
        mkdir(&indexes)?;
        let index = indexes.join(files::hash(root.as_os_str().as_encoded_bytes()));
        let seen = fs::read(&index)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let store = Self {
            dir,
            index,
            seen,
            changed: false,
            link,
            files: Map::new(),
        };
        store.prune(&indexes);
        Ok(store)
    }
    fn blob(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }
    /// What a path held the last time, if its stamp is the same and the copy is still here.
    pub fn known(&self, key: &str, stamp: &str) -> Option<String> {
        self.seen
            .get(key)
            .filter(|(s, id)| s == stamp && self.blob(id).is_file())
            .map(|v| v.1.clone())
    }
    pub fn remember(&mut self, key: String, stamp: String, id: &str) {
        self.changed = true;
        self.seen.insert(key, (stamp, id.into()));
    }
    fn stamp(m: &fs::Metadata) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.size(),
            m.mode(),
            m.ctime(),
            m.ctime_nsec()
        )
    }
    /// Copies a file in and names it by its content and executable bit.
    pub fn add(&self, from: &Path) -> Result<String> {
        let tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        fs::copy(from, tmp.path())?;
        let sum = files::digest(tmp.path())?;
        let exe = from.metadata()?.permissions().mode() & 0o100 != 0;
        let id = format!("{sum}{}", if exe { "x" } else { "" });
        if !self.blob(&id).is_file() {
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(if exe { 0o755 } else { 0o644 }))?;
            // The date depends on the content alone: checkouts that send to the
            // same mirror agree, and rsync needs to read neither side.
            let seconds = 1_500_000_000 + u64::from_str_radix(&sum[..12], 16)? % 200_000_000;
            tmp.as_file()
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))?;
            tmp.persist(self.blob(&id))?;
        }
        Ok(id)
    }
    /// The content of a working file, read only if it changed since the last time.
    pub fn working(&mut self, rel: &Path, from: &Path) -> Result<String> {
        let before = from.metadata()?;
        let (key, stamp) = (format!("w:{}", rel.display()), Self::stamp(&before));
        if let Some(id) = self.known(&key, &stamp) {
            return Ok(id);
        }
        let id = self.add(from)?;
        ensure!(
            Self::stamp(&from.metadata()?) == stamp,
            "{} changed while it was read. Run it again",
            rel.display()
        );
        // A later write within the clock's resolution would leave the same stamp.
        if now().saturating_sub(before.ctime() as u64 * 1000) > 2000 {
            self.remember(key, stamp, &id);
        }
        Ok(id)
    }
    pub fn place(&mut self, id: &str, rel: &Path, target: &Path) -> Result<()> {
        let blob = self.blob(id);
        if !self.link || fs::hard_link(&blob, target).is_err() {
            fs::copy(&blob, target)?;
            fs::File::open(target)?.set_modified(blob.metadata()?.modified()?)?;
        }
        self.files.insert(rel.to_owned(), id.into());
        Ok(())
    }
    pub fn finish(self) -> Result<Map<PathBuf, String>> {
        if self.changed {
            queue::save(&self.index, &self.seen)?
        }
        Ok(self.files)
    }
    // Once a day. A file that a snapshot still links to has more than one name.
    fn prune(&self, indexes: &Path) {
        let mark = self.dir.join(".pruned");
        let old = |m: &fs::Metadata, limit: Duration| {
            now().saturating_sub(m.ctime() as u64 * 1000) > limit.as_millis() as u64
        };
        if mark
            .metadata()
            .is_ok_and(|m| !old(&m, Duration::from_secs(86400)))
        {
            return;
        }
        let _ = fs::write(&mark, b"cfleet");
        for dir in [&self.dir, indexes] {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.path() != mark
                    && e.metadata()
                        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && old(&m, KEEP))
                {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }
}
