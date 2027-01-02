// The end of a job's output, kept for a while if the job fails. Only where
// machines.toml asks for it: output can hold anything, secrets included.
use crate::*;
use std::{
    collections::VecDeque,
    fs::File,
    io::{ErrorKind, PipeReader, Read, pipe},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::fs::MetadataExt,
    },
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

const FILES: usize = 200;
const AGE_MS: u64 = 14 * 86_400_000;
/// The most a pipe holds. What a job wrote before it ended is no more than this.
const PIPE: usize = 1 << 20;

/// The end of what came through two pipes, in the order it arrived. That order
/// is partly chance, so neither takes more than half from the other: a long
/// output must not push out the error that came just before it.
#[derive(Default)]
struct End {
    parts: VecDeque<(usize, VecDeque<u8>)>,
    size: [usize; 2],
}
impl End {
    fn add(&mut self, most: usize, pipe: usize, data: &[u8]) {
        let data = &data[data.len().saturating_sub(most)..];
        match self.parts.back_mut() {
            Some((last, bytes)) if *last == pipe => bytes.extend(data),
            _ => self.parts.push_back((pipe, data.iter().copied().collect())),
        }
        self.size[pipe] += data.len();
        while self.size[0] + self.size[1] > most {
            let over = self.size[0] + self.size[1] - most;
            let size = self.size;
            let oldest = |(pipe, _): &(usize, _)| size[*pipe] > most / 2;
            let Some(i) = self.parts.iter().position(oldest) else {
                return;
            };
            let (pipe, bytes) = &mut self.parts[i];
            let n = over.min(bytes.len()).min(size[*pipe] - most / 2);
            bytes.drain(..n);
            self.size[*pipe] -= n;
            if bytes.is_empty() {
                self.parts.remove(i);
            }
        }
    }
}
/// The last bytes of what passes through.
#[derive(Clone)]
pub struct Tail {
    most: usize,
    end: Arc<Mutex<End>>,
}
impl Tail {
    pub fn new(pool: &Pool) -> Option<Self> {
        pool.failed_output_kb.map(|kb| Self {
            most: kb as usize * 1024,
            end: Arc::default(),
        })
    }
    fn add(&self, pipe: usize, data: &[u8]) {
        let mut end = self.end.lock().unwrap_or_else(PoisonError::into_inner);
        end.add(self.most, pipe, data)
    }
    /// Keeps it under the attempt's name if the job failed. Trouble here is no
    /// reason to change how the job ends.
    pub fn keep(&self, home: &Path, job: &Job, how: &str) {
        let end = self.end.lock().unwrap_or_else(PoisonError::into_inner);
        if job.quick
            || end.parts.is_empty()
            || matches!(how, "passed" | "stopped" | "cancelled" | "held" | "offline")
        {
            return;
        }
        let write = || -> Result<()> {
            let dir = home.join("failed");
            mkdir(&dir)?;
            // Readable for this account alone, as every temporary file is made.
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            for (_, bytes) in &end.parts {
                let (a, b) = bytes.as_slices();
                tmp.write_all(a)?;
                tmp.write_all(b)?;
            }
            tmp.persist(dir.join(name(job)))?;
            prune(&dir);
            Ok(())
        };
        if let Err(e) = write() {
            fault(&format!("the failed job's output wasn't kept: {e:#}"))
        }
    }
}
// The ledger counts the starts alone, and is where this is looked up.
fn name(job: &Job) -> String {
    format!("{}-{}", job.id, job.starts())
}
fn prune(dir: &Path) {
    let mut files = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.mtime() as u64 * 1000, e.path())))
        .collect::<Vec<_>>();
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (i, (at, path)) in files.into_iter().enumerate() {
        if i >= FILES || now().saturating_sub(at) > AGE_MS {
            let _ = fs::remove_file(path);
        }
    }
}
/// What `cfleet failed` shows, oldest first. With a job, only that one's attempts.
pub fn kept(home: &Path, job: Option<&str>) -> Result<Value> {
    let rows = read_log(home)?
        .into_iter()
        .filter(|r| job.is_none_or(|id| r.job.id == id || name(&r.job) == id))
        .filter_map(|r| {
            let raw = fs::read(home.join("failed").join(name(&r.job))).ok()?;
            Some(json!({
                "id":name(&r.job),"project":r.job.project,"lane":r.job.lane,"label":r.job.label,
                "machine":r.job.machine,"ended":r.ended,"how":r.how,"code":r.code,
                "output":String::from_utf8_lossy(&raw),
            }))
        })
        .collect::<Vec<_>>();
    if let Some(id) = job {
        ensure!(!rows.is_empty(), "no output is kept for a job {id}");
    }
    Ok(json!({"failed":rows}))
}

/// Whether a command would notice that a pipe stands in for this. A terminal is
/// one, and so is a file it may seek in, unless everything is appended to it.
fn replaceable(fd: BorrowedFd) -> Result<bool> {
    if unsafe { libc::isatty(fd.as_raw_fd()) } == 1 {
        return Ok(false);
    }
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    Ok(flags & libc::O_APPEND != 0 || !File::from(fd.try_clone_to_owned()?).metadata()?.is_file())
}
fn same(a: BorrowedFd, b: BorrowedFd) -> Result<bool> {
    let a = File::from(a.try_clone_to_owned()?).metadata()?;
    let b = File::from(b.try_clone_to_owned()?).metadata()?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Passes a command's output on to where it would have gone by itself.
pub struct Tee {
    ended: Arc<AtomicBool>,
    pumps: Vec<thread::JoinHandle<()>>,
}
impl Tee {
    /// `far`: it runs over ssh, where its output never was this terminal or file.
    pub fn attach(tail: &Tail, command: &mut Command, far: bool) -> Result<Self> {
        let (out, err) = (std::io::stdout(), std::io::stderr());
        let (out, err) = (out.as_fd(), err.as_fd());
        let mut tee = Self {
            ended: Arc::default(),
            pumps: vec![],
        };
        let both = same(out, err)?;
        if far || replaceable(out)? {
            let (from, to) = pipe()?;
            if both {
                // One pipe for both, or their lines could change places.
                command.stderr(to.try_clone()?);
            }
            command.stdout(to);
            tee.pump(tail, from, out)?;
        }
        if !both && (far || replaceable(err)?) {
            let (from, to) = pipe()?;
            command.stderr(to);
            tee.pump(tail, from, err)?;
        }
        Ok(tee)
    }
    fn pump(&mut self, tail: &Tail, from: PipeReader, to: BorrowedFd) -> Result<()> {
        let (tail, ended, pipe) = (tail.clone(), self.ended.clone(), self.pumps.len());
        let to = File::from(to.try_clone_to_owned()?);
        self.pumps
            .push(thread::spawn(move || pass(from, to, &tail, pipe, &ended)));
        Ok(())
    }
    /// After the command has ended: pass on what is still in the pipes.
    pub fn finish(self) {
        self.ended.store(true, Ordering::SeqCst);
        for pump in self.pumps {
            let _ = pump.join();
        }
    }
}
fn ready(fd: i32, events: libc::c_short, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}
// A process the job left behind can hold the pipe open, so the end of the
// command ends this as well, not only the end of the pipe.
fn pass(mut from: PipeReader, mut to: File, tail: &Tail, pipe: usize, ended: &AtomicBool) {
    let mut buffer = [0; 16384];
    let mut left = PIPE;
    while left > 0 {
        // Ask before looking: what came in between is then seen next time.
        let over = ended.load(Ordering::SeqCst);
        if !ready(from.as_raw_fd(), libc::POLLIN, if over { 0 } else { 50 }) {
            if over {
                return;
            }
            continue;
        }
        let n = match from.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        tail.add(pipe, &buffer[..n]);
        // Nobody reads any more. Closing the pipe tells the job, as it would
        // have noticed without one in between.
        if !write(&mut to, &buffer[..n]) {
            return;
        }
        if over {
            left = left.saturating_sub(n);
        }
    }
}
fn write(to: &mut File, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        match to.write(data) {
            Ok(0) => return false,
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => (),
            // The caller's end may be one that doesn't wait.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                ready(to.as_raw_fd(), libc::POLLOUT, 1000);
            }
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_pipe_does_not_push_out_the_other() {
        let end = |parts: &[(usize, &str)]| {
            let mut end = End::default();
            for (pipe, text) in parts {
                end.add(10, *pipe, text.as_bytes())
            }
            let bytes = end.parts.into_iter().flat_map(|(_, b)| b).collect();
            String::from_utf8(bytes).unwrap()
        };
        assert_eq!(end(&[(0, "0123456789abc")]), "3456789abc");
        assert_eq!(end(&[(1, "err"), (0, "0123456789abc")]), "err6789abc");
        assert_eq!(end(&[(0, "0123456789abc"), (1, "err")]), "6789abcerr");
        let both = [(0, "01234567"), (1, "abcdefgh"), (0, "89")];
        assert_eq!(end(&both), "567defgh89");
        let many: Vec<_> = (0..40).map(|i| (i % 2, "xy")).collect();
        assert_eq!(end(&many).len(), 10);
    }
}
