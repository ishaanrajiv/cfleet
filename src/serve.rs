// `cfleet serve`: the API over HTTP, for as long as it runs. No job depends on it.
// Clients never make it ask a machine: it asks by itself, once for all of them,
// and only while somebody looks.
use crate::{
    api::{Answer, Seen, Source, View},
    *,
};
use std::{
    collections::VecDeque,
    io::{BufReader, Read, Seek, SeekFrom},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    process::{Child, ChildStdin, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

#[derive(Args)]
pub struct Serve {
    /// Address and port. Another one than 127.0.0.1 needs the token from every client
    #[arg(long, default_value = "127.0.0.1:7373")]
    listen: SocketAddr,
    /// Ask every client for the token in this file, which is created if it isn't there
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Seconds between two readings of a machine
    #[arg(long,default_value_t=10,value_parser=clap::value_parser!(u64).range(2..=3600))]
    every: u64,
    /// Keep reading when nobody looks, so that /samples has no gaps
    #[arg(long)]
    always: bool,
    /// Name a reverse proxy passes on, such as fleet.example.com. May be repeated
    #[arg(long)]
    allow_host: Vec<String>,
    /// Let pages of this origin read it, such as https://dash.example.com. May be repeated
    #[arg(long)]
    allow_origin: Vec<String>,
}

/// An open session to `__vitals` on a machine.
struct Link {
    child: Child,
    input: ChildStdin,
    lines: mpsc::Receiver<String>,
}
impl Link {
    fn open(home: &Path, host: &str, os: &str) -> Result<Self> {
        let bin = worker::prepare(home, host, "probe", os)?;
        let mut child = files::ssh_alone(host)
            .arg(format!("exec {bin} __vitals"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(|l| l.ok()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut link = Self {
            child,
            input,
            lines,
        };
        link.ask("ping")?;
        Ok(link)
    }
    fn ask(&mut self, question: &str) -> Result<String> {
        writeln!(self.input, "{question}")?;
        self.lines
            .recv_timeout(Duration::from_secs(15))
            .context("it doesn't answer")
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
/// Asks one machine, and keeps what makes the next time cheaper.
pub struct Asker {
    home: PathBuf,
    sampler: Option<vitals::Sampler>,
    link: Option<Link>,
}
impl Asker {
    pub fn new(home: &Path, m: &Machine) -> Self {
        Self {
            home: home.into(),
            sampler: m.ssh.is_none().then(|| vitals::Sampler::new(home.into())),
            link: None,
        }
    }
    fn hang_up(&mut self) {
        self.link = None;
    }
    fn remote(&mut self, host: &str, m: &Machine) -> Result<(f64, vitals::Vitals)> {
        if self.link.is_none() {
            self.link = Some(Link::open(&self.home, host, &m.os)?);
        }
        let link = self.link.as_mut().unwrap();
        let start = Instant::now();
        ensure!(link.ask("ping")? == "pong", "unexpected answer");
        let latency = (start.elapsed().as_secs_f64() * 10_000.).round() / 10.;
        let answer = link.ask(&serde_json::to_string(&m.limits)?)?;
        Ok((latency, serde_json::from_str(&answer)?))
    }
    pub fn look(&mut self, m: &Machine) -> Seen {
        let good = |latency_ms, v| Seen {
            connected: true,
            latency_ms,
            vitals: Some(v),
            sampled_at: Some(now()),
            checked_at: Some(now()),
            ..Default::default()
        };
        if let Some(s) = &mut self.sampler {
            return good(None, s.sample(&m.limits));
        }
        let host = m.ssh.as_deref().unwrap();
        // A session that was open may have died while nobody used it.
        let mut left = 1 + u8::from(self.link.is_some());
        let mut asked = false;
        loop {
            match self.remote(host, m) {
                Ok((latency, v)) => return good(Some(latency), v),
                Err(e) => {
                    self.hang_up();
                    left -= 1;
                    if left > 0 {
                        continue;
                    }
                    let problem = match setup::diagnose(&self.home, host, &m.os) {
                        // It answers now, so what failed may have passed.
                        None if !asked => {
                            asked = true;
                            left = 1;
                            continue;
                        }
                        None => {
                            setup::Problem::new("worker", format!("{e:#}"), "Run `cfleet doctor`")
                        }
                        Some(p) => p,
                    };
                    return Seen {
                        checked_at: Some(now()),
                        problem: Some(problem),
                        ..Default::default()
                    };
                }
            }
        }
    }
}

const LOOKING: Duration = Duration::from_secs(90);
const BATTERY: u64 = 60;
const KEPT: u64 = 24 * 3_600_000;
struct Inner {
    pool: Arc<Pool>,
    /// Goes up when machines.toml changes. The threads of the old list then end.
    list: u64,
    warnings: Vec<String>,
    seen: Map<String, Seen>,
    samples: Map<String, VecDeque<(u64, Value)>>,
    /// Goes up with every reading.
    version: u64,
    asked: Option<Instant>,
    streams: usize,
}
struct Hub {
    home: PathBuf,
    every: u64,
    always: bool,
    inner: Mutex<Inner>,
    changed: Condvar,
}
impl Hub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn wait<'a>(&self, inner: MutexGuard<'a, Inner>, time: Duration) -> MutexGuard<'a, Inner> {
        self.changed
            .wait_timeout(inner, time)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }
    fn watched(&self, inner: &Inner) -> bool {
        self.always || inner.streams > 0 || inner.asked.is_some_and(|t| t.elapsed() < LOOKING)
    }
    fn follow(self: Arc<Self>, name: String, list: u64) {
        let mut failures = 0u32;
        let mut asker = None;
        loop {
            let pool = {
                let mut inner = self.lock();
                loop {
                    if worker::cancelled() || inner.list != list {
                        return;
                    }
                    let next = inner.seen.get(&name).and_then(|s| s.next_check_at);
                    let left = next.map_or(0, |t| t.saturating_sub(now()));
                    let watched = self.watched(&inner);
                    if watched && left == 0 {
                        break inner.pool.clone();
                    }
                    if !watched && let Some(a) = &mut asker {
                        Asker::hang_up(a)
                    }
                    let nap = if watched { left.min(1000) } else { 1000 };
                    inner = self.wait(inner, Duration::from_millis(nap));
                }
            };
            let m = &pool.machine[&name];
            let asker = asker.get_or_insert_with(|| Asker::new(&self.home, m));
            let mut new = asker.look(m);
            let battery = new
                .vitals
                .as_ref()
                .is_some_and(|v| v.power.source.as_deref() == Some("battery"));
            let pause = if !new.connected {
                failures += 1;
                (30 << (failures - 1).min(4)).min(300)
            } else if battery && m.ssh.is_some() {
                // An open session would keep its radio awake.
                asker.hang_up();
                self.every.max(BATTERY)
            } else {
                self.every
            };
            new.next_check_at = Some(now() + pause * 1000);
            let mut inner = self.lock();
            if inner.list != list {
                return;
            }
            if new.connected {
                failures = 0;
                let row = sample(&new);
                let rows = inner.samples.entry(name.clone()).or_default();
                rows.push_back((now(), row));
                while rows.front().is_some_and(|(t, _)| t + KEPT < now()) {
                    rows.pop_front();
                }
            } else if let Some(old) = inner.seen.remove(&name) {
                new.vitals = old.vitals;
                new.sampled_at = old.sampled_at;
            }
            inner.seen.insert(name.clone(), new);
            inner.version += 1;
            self.changed.notify_all();
        }
    }
    /// Reads machines.toml again when it changes. A broken one changes nothing.
    fn reload(self: &Arc<Self>, raw: &str) {
        let mut inner = self.lock();
        match Pool::parse(raw).and_then(|p| {
            ensure!(
                p.coordinator.is_none(),
                "another machine is the coordinator now"
            );
            Ok(p)
        }) {
            Ok(pool) => {
                let old = std::mem::replace(&mut inner.pool, Arc::new(pool));
                let new = inner.pool.clone();
                let same = |n: &String| {
                    old.machine
                        .get(n)
                        .zip(new.machine.get(n))
                        .is_some_and(|(a, b)| {
                            a.ssh == b.ssh && a.os == b.os && a.enabled == b.enabled
                        })
                };
                inner.seen.retain(|n, _| same(n));
                inner.samples.retain(|n, _| same(n));
                inner.list += 1;
                inner.warnings.clear();
                self.start(&inner);
            }
            Err(e) => {
                inner.warnings = vec![format!(
                    "machines.toml doesn't load, so the last good one still holds: {e:#}"
                )]
            }
        }
        inner.version += 1;
        self.changed.notify_all();
    }
    fn start(self: &Arc<Self>, inner: &Inner) {
        for (name, m) in &inner.pool.machine {
            if m.enabled {
                let (hub, name, list) = (self.clone(), name.clone(), inner.list);
                thread::spawn(move || hub.follow(name, list));
            }
        }
    }
    fn current(&self, inner: &Inner) -> View {
        View {
            pool: inner.pool.clone(),
            seen: inner.seen.clone(),
            warnings: inner.warnings.clone(),
        }
    }
}
fn sample(s: &Seen) -> Value {
    let v = s.vitals.as_ref().unwrap();
    let gpu = v
        .gpus
        .iter()
        .filter_map(|g| g.used_percent)
        .reduce(f64::max);
    json!({
        "at":api::time(now()),
        "cpu_used_percent":v.cpu.used_percent,"load_1m":v.cpu.load_1m,
        "memory_used_percent":v.memory.used_percent,"swap_used_bytes":v.memory.swap_used_bytes,
        "disk_available_bytes":v.disk.available_bytes,
        "disk_read_bytes_per_second":v.disk.read_bytes_per_second,
        "disk_written_bytes_per_second":v.disk.written_bytes_per_second,
        "network_received_bytes_per_second":v.network.received_bytes_per_second,
        "network_sent_bytes_per_second":v.network.sent_bytes_per_second,
        "gpu_used_percent":gpu,"cpu_celsius":v.thermal.cpu_celsius,
        "battery_percent":v.power.battery_percent,"latency_ms":s.latency_ms,
        "jobs":v.jobs.len(),
    })
}
impl Source for Arc<Hub> {
    /// What is known, at once. Only when nobody has looked for a while does it
    /// wait for new readings, and then not for a machine that takes long.
    fn view(&self) -> Result<View> {
        let mut inner = self.lock();
        inner.asked = Some(Instant::now());
        self.changed.notify_all();
        let start = Instant::now();
        loop {
            let late = inner.pool.machine.iter().any(|(n, m)| {
                m.enabled
                    && inner
                        .seen
                        .get(n)
                        .and_then(|s| s.next_check_at)
                        .is_none_or(|t| t + 5000 < now())
            });
            if !late || start.elapsed() > Duration::from_secs(4) || worker::cancelled() {
                return Ok(self.current(&inner));
            }
            inner = self.wait(inner, Duration::from_millis(200));
        }
    }
    fn samples(&self, since: u64, machine: Option<&str>) -> Option<Value> {
        let mut inner = self.lock();
        inner.asked = Some(Instant::now());
        self.changed.notify_all();
        let rows: Map<_, Vec<_>> = inner
            .samples
            .iter()
            .filter(|(n, _)| machine.is_none_or(|k| k == *n))
            .map(|(n, rows)| {
                let new = rows.iter().filter(|(t, _)| *t >= since);
                (n, new.map(|(_, v)| v).collect())
            })
            .collect();
        Some(json!({"at":api::time(now()),"every_seconds":self.every,"machines":rows}))
    }
}

struct Request {
    method: String,
    target: String,
    headers: Map<String, String>,
}
fn receive(stream: &mut TcpStream) -> Result<Request> {
    let start = Instant::now();
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut data = vec![];
    let mut part = [0; 2048];
    let end = loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        ensure!(
            data.len() < 16384 && start.elapsed() < Duration::from_secs(5),
            "request too long"
        );
        let n = stream.read(&mut part)?;
        ensure!(n > 0, "closed");
        data.extend(&part[..n]);
    };
    let text = std::str::from_utf8(&data[..end])?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        bail!("not a request")
    };
    ensure!(
        version.starts_with("HTTP/1.") && target.starts_with('/'),
        "not a request"
    );
    let mut headers = Map::new();
    for line in lines {
        let (k, v) = line.split_once(':').context("not a header")?;
        // Of two, neither can be trusted.
        ensure!(
            headers
                .insert(k.to_ascii_lowercase(), v.trim().to_owned())
                .is_none()
                || !k.eq_ignore_ascii_case("host") && !k.eq_ignore_ascii_case("authorization"),
            "repeated header"
        );
    }
    Ok(Request {
        method: method.into(),
        target: target.into(),
        headers,
    })
}
struct Door {
    token: Option<String>,
    hosts: Vec<String>,
    origins: Vec<String>,
}
impl Door {
    /// A page elsewhere can point its own name at this address, and would then
    /// read it from the owner's browser. The Host header gives that away.
    fn known(&self, host: Option<&String>) -> bool {
        let Some(host) = host else {
            return false;
        };
        let name = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(""),
            None => host.rsplit_once(':').map_or(host.as_str(), |(n, _)| n),
        };
        name.eq_ignore_ascii_case("localhost")
            || name.parse::<IpAddr>().is_ok()
            || self.hosts.iter().any(|h| h.eq_ignore_ascii_case(name))
    }
    fn refuse(&self, r: &Request) -> Option<Answer> {
        let path = r.target.split('?').next().unwrap_or("");
        if path == "/healthz" {
            return None;
        }
        if let Some(token) = &self.token {
            let given = r
                .headers
                .get("authorization")
                .and_then(|v| v.split_once(' '))
                .filter(|(kind, _)| kind.eq_ignore_ascii_case("bearer"))
                .map_or("", |(_, t)| t.trim());
            // Digests have one length and take the same time to compare.
            let (a, b) = (files::hash(given.as_bytes()), files::hash(token.as_bytes()));
            let differ = a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y));
            return (differ != 0).then(|| {
                Answer::error(
                    401,
                    "unauthorized",
                    "Send the header `Authorization: Bearer <token>`",
                )
            });
        }
        (!self.known(r.headers.get("host"))).then(|| {
            Answer::error(
                403,
                "unknown_host",
                "Use localhost or an address, or start it with --allow-host <name>",
            )
        })
    }
}
fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        _ => "Service Unavailable",
    }
}
fn head(code: u16, kind: &str, more: &str) -> String {
    format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n{more}",
        reason(code)
    )
}
fn send(stream: &mut TcpStream, a: &Answer, more: &str, body: bool) -> Result<()> {
    let mut out = head(a.code, a.kind, more);
    out.push_str(&format!("Content-Length: {}\r\n\r\n", a.body.len()));
    if body {
        out.push_str(&a.body)
    }
    stream.write_all(out.as_bytes())?;
    Ok(())
}
struct Watching<'a>(&'a Hub);
impl Drop for Watching<'_> {
    fn drop(&mut self) {
        self.0.lock().streams -= 1;
    }
}
/// The queue and the record as files: their identity tells that they changed.
fn stamp(path: &Path) -> (u64, i64, i64, u64) {
    path.metadata().map_or((0, 0, 0, 0), |m| {
        (m.ino(), m.mtime(), m.mtime_nsec(), m.len())
    })
}
/// Reads what is added to the ledger. It may be replaced by its later half.
struct Follow {
    path: PathBuf,
    file: Option<fs::File>,
    read: u64,
}
impl Follow {
    fn new(path: PathBuf) -> Self {
        let file = fs::File::open(&path).ok();
        let read = file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len());
        Self { path, file, read }
    }
    /// The whole lines since the last time.
    fn rest(&mut self) -> Result<Vec<u8>> {
        let Some(file) = &mut self.file else {
            return Ok(vec![]);
        };
        file.seek(SeekFrom::Start(self.read))?;
        let mut new = vec![];
        file.read_to_end(&mut new)?;
        // The last line may still be on its way.
        new.truncate(new.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
        self.read += new.len() as u64;
        Ok(new)
    }
    fn lines(&mut self) -> Result<Vec<u8>> {
        let mut new = self.rest()?;
        let here = |f: &fs::File| f.metadata().map(|m| (m.dev(), m.ino())).ok();
        let there = self.path.metadata().map(|m| (m.dev(), m.ino())).ok();
        if there.is_some() && self.file.as_ref().and_then(here) != there {
            // The old file is still open. All that was ever in it has been
            // read, and its last line is in the new one.
            new.extend(self.rest()?);
            let last = self.last()?;
            self.file = Some(fs::File::open(&self.path)?);
            self.read = 0;
            let all = self.rest()?;
            let seen = last.and_then(|last| {
                let at = all.windows(last.len()).rposition(|w| w == last)?;
                Some(at + last.len())
            });
            new.extend(&all[seen.unwrap_or(0)..]);
        }
        Ok(new)
    }
    /// The last whole line of the file.
    fn last(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(file) = &mut self.file else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(self.read.saturating_sub(1 << 20)))?;
        let mut end = vec![];
        file.take(self.read.min(1 << 20)).read_to_end(&mut end)?;
        let Some(text) = end.strip_suffix(b"\n") else {
            return Ok(None);
        };
        let start = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        Ok(Some(end[start..].to_vec()))
    }
}
fn stream(hub: &Arc<Hub>, out: &mut TcpStream, more: &str) -> Result<()> {
    out.write_all((head(200, "text/event-stream", more) + "\r\n").as_bytes())?;
    hub.lock().streams += 1;
    let _watching = Watching(hub);
    let state = hub.home.join("state.json");
    let mut ledger = Follow::new(hub.home.join("jobs.jsonl"));
    let mut last = (u64::MAX, (0, 0, 0, 0));
    let mut said = Instant::now();
    let mut first = true;
    while !worker::cancelled() {
        // The mark is taken before the reading, so a change in between is sent next time.
        let current = (hub.lock().version, stamp(&state));
        if current != last {
            let view = if first {
                hub.view()?
            } else {
                hub.current(&hub.lock())
            };
            first = false;
            last = current;
            write!(
                out,
                "event: status\ndata: {}\n\n",
                api::status(&hub.home, &view)?
            )?;
            // Making the document may tidy the queue. That is no news.
            said = Instant::now();
        }
        for r in ledger
            .lines()?
            .split(|b| *b == b'\n')
            .filter_map(|l| serde_json::from_slice(l).ok())
        {
            write!(out, "event: job_ended\ndata: {}\n\n", api::ended(&r))?;
        }
        if said.elapsed() > Duration::from_secs(15) {
            out.write_all(b": still here\n\n")?;
            said = Instant::now();
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}
fn handle(hub: &Arc<Hub>, door: &Door, mut s: TcpStream) -> Result<()> {
    // Accepted sockets inherit this on macOS.
    s.set_nonblocking(false)?;
    let r = match receive(&mut s) {
        Ok(r) => r,
        Err(e) => {
            let a = Answer::error(400, "bad_request", format!("{e:#}"));
            return send(&mut s, &a, "", true);
        }
    };
    let mut more = String::new();
    if !door.origins.is_empty() {
        more.push_str("Vary: Origin\r\n");
        if let Some(o) = r.headers.get("origin").filter(|o| door.origins.contains(o)) {
            more.push_str(&format!("Access-Control-Allow-Origin: {o}\r\n"));
            if r.method == "OPTIONS" {
                // A browser asks this first, without the token.
                more.push_str("Access-Control-Allow-Headers: Authorization\r\nAccess-Control-Allow-Methods: GET\r\n");
                s.write_all((head(204, "text/plain", &more) + "\r\n").as_bytes())?;
                return Ok(());
            }
        }
    }
    let body = r.method != "HEAD";
    let answer = if let Some(a) = door.refuse(&r) {
        a
    } else if r.method != "GET" && body {
        Answer::error(
            405,
            "read_only",
            "The API only reads. Use the cfleet command to change something",
        )
    } else if r.method == "GET" && r.target == "/api/v1/events" {
        return stream(hub, &mut s, &more);
    } else {
        let path = r.target.split('?').next().unwrap_or("");
        if path == "/" || path.starts_with("/api/v1") || path == "/metrics" || path == "/healthz" {
            api::respond(&hub.home, &r.target, hub)
        } else {
            Answer::error(
                404,
                "not_found",
                "Everything is below /api/v1, which lists what there is",
            )
        }
    };
    send(&mut s, &answer, &more, body)
}
fn token(path: &Path) -> Result<String> {
    if !path.try_exists()? {
        let mut raw = [0u8; 32];
        fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
        fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?
            .write_all(format!("{}\n", files::hash(&raw)).as_bytes())?;
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let text = text.trim();
    ensure!(
        text.len() >= 16 && !text.contains(char::is_whitespace),
        "{}: a token is one word of 16 characters or more",
        path.display()
    );
    Ok(text.into())
}
pub fn run(home: &Path, pool: Pool, opts: Serve, json: bool) -> Result<i32> {
    ensure!(
        pool.coordinator.is_none(),
        "the queue is on the coordinator, so `cfleet serve` runs there"
    );
    // Whoever can reach the port could read it, so a wider one is never open.
    let file = opts
        .token_file
        .or_else(|| (!opts.listen.ip().is_loopback()).then(|| home.join("api-token")));
    let door = Arc::new(Door {
        token: file.as_deref().map(token).transpose()?,
        hosts: opts.allow_host,
        origins: opts.allow_origin,
    });
    let listener =
        TcpListener::bind(opts.listen).with_context(|| format!("listen on {}", opts.listen))?;
    listener.set_nonblocking(true)?;
    worker::signals();
    let url = format!("http://{}/api/v1", listener.local_addr()?);
    let mut out = std::io::stdout();
    if json {
        writeln!(out, "{}", json!({"url":url,"token_file":file}))?;
    } else {
        writeln!(out, "cfleet: the API is at {url}")?;
        if let Some(f) = &file {
            writeln!(out, "cfleet: clients send the token in {}", f.display())?;
        }
    }
    out.flush()?;
    let config = home.join("machines.toml");
    let mut raw = fs::read_to_string(&config)?;
    let hub = Arc::new(Hub {
        home: home.into(),
        every: opts.every,
        always: opts.always,
        inner: Mutex::new(Inner {
            pool: pool.into(),
            list: 0,
            warnings: vec![],
            seen: Map::new(),
            samples: Map::new(),
            version: 0,
            asked: None,
            streams: 0,
        }),
        changed: Condvar::new(),
    });
    hub.start(&hub.lock());
    let open = Arc::new(AtomicUsize::new(0));
    let mut checked = Instant::now();
    while !worker::cancelled() {
        match listener.accept() {
            Ok((mut s, _)) => {
                if open.fetch_add(1, Ordering::Relaxed) >= 64 {
                    open.fetch_sub(1, Ordering::Relaxed);
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                    let busy = Answer::error(503, "busy", "Too many connections");
                    let _ = send(&mut s, &busy, "", true);
                    continue;
                }
                let (hub, door, open) = (hub.clone(), door.clone(), open.clone());
                thread::spawn(move || {
                    struct Leave(Arc<AtomicUsize>);
                    impl Drop for Leave {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    let _leave = Leave(open);
                    // The client left. Nobody is there to tell.
                    let _ = handle(&hub, &door, s);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                use std::os::fd::AsRawFd;
                let mut wait = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    libc::poll(&mut wait, 1, 500);
                }
            }
            // Such as too many open files. It may pass.
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
        if checked.elapsed() > Duration::from_secs(2) {
            checked = Instant::now();
            let new = fs::read_to_string(&config).unwrap_or_default();
            if new != raw {
                hub.reload(&new);
                raw = new;
            }
        }
    }
    hub.changed.notify_all();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_shortened_ledger_loses_and_repeats_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.jsonl");
        let add = |text: &str| {
            let mut f = fs::File::options();
            let mut f = f.create(true).append(true).open(&path).unwrap();
            f.write_all(text.as_bytes()).unwrap();
        };
        let replace = |text: &str| {
            fs::write(dir.path().join("new"), text).unwrap();
            fs::rename(dir.path().join("new"), &path).unwrap();
        };
        let mut follow = Follow::new(path.clone());
        let mut next = || String::from_utf8(follow.lines().unwrap()).unwrap();
        assert_eq!(next(), "");
        add("1\n2\n");
        assert_eq!(next(), "1\n2\n");
        // Each record is added first, and then the file may be shortened.
        add("3\n4\n5\n");
        replace("4\n5\n");
        assert_eq!(next(), "3\n4\n5\n");
        add("6\n7\n8\n");
        replace("7\n8\n9\n");
        assert_eq!(next(), "6\n7\n8\n9\n");
        add("half");
        assert_eq!(next(), "");
        add("\n");
        assert_eq!(next(), "half\n");
    }
}
