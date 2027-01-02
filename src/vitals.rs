// What a machine reports about itself, for the API. Whatever it can't tell is
// null, never zero: a reader must not take "unknown" for "none".
use crate::{limits::capture, *};
use std::{collections::BTreeSet, os::fd::AsRawFd, os::unix::fs::FileExt, time::Instant};

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Vitals {
    pub system: System,
    pub cpu: Cpu,
    pub memory: Memory,
    pub disk: Disk,
    pub network: Network,
    pub power: Power,
    pub thermal: Thermal,
    pub gpus: Vec<Gpu>,
    pub owner: Owner,
    /// How the coordinator's connection arrives. None on the coordinator itself.
    pub route: Option<String>,
    pub window_seconds: f64,
    /// Running jobs, by their permit.
    pub jobs: Map<String, Usage>,
    /// What admission would look at.
    pub reading: limits::Reading,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct System {
    pub os: String,
    pub os_name: Option<String>,
    pub os_version: Option<String>,
    pub architecture: String,
    pub booted_at: Option<u64>,
    pub cfleet_version: String,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Cpu {
    pub model: Option<String>,
    pub cores: u64,
    pub performance_cores: Option<u64>,
    pub efficiency_cores: Option<u64>,
    pub used_cores: Option<f64>,
    pub used_percent: Option<f64>,
    pub load_1m: Option<f64>,
    pub load_5m: Option<f64>,
    pub load_15m: Option<f64>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Memory {
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub used_percent: Option<f64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
}
/// Of the volume that holds cfleet's files there.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Disk {
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub used_percent: Option<f64>,
    pub read_bytes_per_second: Option<f64>,
    pub written_bytes_per_second: Option<f64>,
}
/// Of the interface that leads to the internet.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Network {
    pub interface: Option<String>,
    /// wifi, ethernet or other
    pub medium: Option<String>,
    pub link_mbps: Option<u64>,
    pub received_bytes_per_second: Option<f64>,
    pub sent_bytes_per_second: Option<f64>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Power {
    /// mains or battery
    pub source: Option<String>,
    pub battery_percent: Option<u64>,
    pub charging: Option<bool>,
    pub battery_seconds_left: Option<u64>,
    pub lid_closed: Option<bool>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Thermal {
    pub cpu_celsius: Option<f64>,
    /// macOS only: nominal, moderate, heavy, trapping or sleeping
    pub pressure: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Gpu {
    pub name: Option<String>,
    pub cores: Option<u64>,
    pub used_percent: Option<f64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    pub celsius: Option<f64>,
    pub watts: Option<f64>,
    pub driver_restarts: Option<u64>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Owner {
    /// Whether somebody used the keyboard or mouse lately
    pub present: Option<bool>,
    pub idle_seconds: Option<u64>,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Usage {
    pub used_cores: Option<f64>,
    pub memory_bytes: u64,
    pub processes: usize,
    pub paused_for: Option<String>,
}

fn round(n: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (n * k).round() / k
}
fn percent(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.).then(|| round((100. * part / whole).clamp(0., 100.), 1))
}
fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
fn read_number(path: impl AsRef<Path>) -> Option<u64> {
    read(path)?.parse().ok()
}
fn names(dir: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    all.sort();
    all
}
/// The value after `key` in "key: value", "key = value" or "\"key\"=value".
fn after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = &text[text.find(key)? + key.len()..];
    let rest = rest.trim_start_matches(['"', ' ', ':', '=', '\t']);
    let end = rest.find([',', '}', '\n']).unwrap_or(rest.len());
    Some(rest[..end].trim().trim_matches('"')).filter(|s| !s.is_empty())
}
fn after_number(text: &str, key: &str) -> Option<u64> {
    let v = after(text, key)?;
    let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    v[..end].parse().ok()
}

/// Counters that only grow. Two of them make a rate.
#[derive(Clone, Default)]
struct Counters {
    at: Option<Instant>,
    cpu: Option<(u64, u64)>,
    network: Option<(u64, u64)>,
    disk: Option<(u64, u64)>,
    jobs: Map<String, f64>,
}
/// Per second. None if a counter began again, as after a new connection.
fn rate(old: Option<(u64, u64)>, new: Option<(u64, u64)>, secs: f64) -> (Option<f64>, Option<f64>) {
    let per = |a: u64, b: u64| b.checked_sub(a).map(|n| (n as f64 / secs).round());
    match (old, new) {
        (Some(a), Some(b)) if secs > 0. => (per(a.0, b.0), per(a.1, b.1)),
        _ => (None, None),
    }
}

#[cfg(target_os = "macos")]
pub fn cpu_ticks() -> Option<(u64, u64)> {
    use std::sync::{Mutex, OnceLock};
    // The kernel's counters have 32 bits, and wrap within weeks.
    static SEEN: Mutex<Option<([u32; 4], [u64; 4])>> = Mutex::new(None);
    static HOST: OnceLock<u32> = OnceLock::new();
    #[allow(deprecated)] // Its replacement is one more dependency.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    let result = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_CPU_LOAD_INFO,
            &raw mut info as libc::host_info64_t,
            &mut count,
        )
    };
    if result != 0 {
        return None;
    }
    let mut seen = SEEN.lock().ok()?;
    let mut sums = [0u64; 4];
    for i in 0..4 {
        sums[i] = match &*seen {
            Some((raw, sum)) => sum[i] + u64::from(info.cpu_ticks[i].wrapping_sub(raw[i])),
            None => info.cpu_ticks[i].into(),
        };
    }
    *seen = Some((info.cpu_ticks, sums));
    let total = sums.iter().sum::<u64>();
    Some((total - sums[libc::CPU_STATE_IDLE as usize], total))
}
#[cfg(not(target_os = "macos"))]
pub fn cpu_ticks() -> Option<(u64, u64)> {
    limits::cpu_ticks()
}

/// Marks a running job, so that what it uses can be told apart. The lock says
/// whether the mark still counts, also after its writer was killed.
pub struct Mark {
    file: fs::File,
    path: PathBuf,
    leader: i32,
}
#[derive(Serialize, Deserialize)]
struct Marked {
    leader: i32,
    paused_for: Option<String>,
}
impl Mark {
    /// Without it the job runs just as well, so a failure is no error.
    pub fn new(base: &Path, key: &str, leader: i32) -> Option<Self> {
        let dir = base.join("running");
        mkdir(&dir).ok()?;
        let path = dir.join(key);
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .ok()?;
        file.try_lock().ok()?;
        let mark = Self { file, path, leader };
        mark.paused(None);
        Some(mark)
    }
    pub fn paused(&self, why: Option<&str>) {
        let text = serde_json::to_vec(&Marked {
            leader: self.leader,
            paused_for: why.map(str::to_owned),
        })
        .unwrap();
        let _ = self.file.set_len(0);
        let _ = self.file.write_all_at(&text, 0);
    }
}
impl Drop for Mark {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
fn marks(base: &Path) -> Map<String, Marked> {
    let mut found = Map::new();
    for path in names(base.join("running")) {
        let Ok(mut file) = fs::File::open(&path) else {
            continue;
        };
        // Shared, so that two readers don't take each other for the owner.
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = fs::remove_file(&path);
            }
            Err(fs::TryLockError::WouldBlock) => {
                let mut text = String::new();
                let _ = std::io::Read::read_to_string(&mut file, &mut text);
                if let (Ok(mark), Some(key)) = (
                    serde_json::from_str(&text),
                    path.file_name().and_then(|n| n.to_str()),
                ) {
                    found.insert(key.to_owned(), mark);
                }
            }
            Err(fs::TryLockError::Error(_)) => (),
        }
    }
    found
}
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    /// Seconds of CPU time, with that of children that ended
    cpu: f64,
    memory: u64,
    /// macOS: the simulators it names, by their identifiers
    names: BTreeSet<String>,
    /// macOS: it is the first process of a simulator
    simulator: bool,
}
/// Identifiers as simctl writes them: 1230571E-04B1-44E0-8336-5C59BB7A18A1.
fn identifiers(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .filter(|s| {
            s.len() == 36
                && s.bytes()
                    .enumerate()
                    .all(|(i, b)| (b == b'-') == matches!(i, 8 | 13 | 18 | 23))
        })
        .map(str::to_ascii_uppercase)
        .collect()
}
fn clock(text: &str) -> Option<f64> {
    text.split(':')
        .try_fold(0., |sum, part| Some(sum * 60. + part.parse::<f64>().ok()?))
}
fn processes() -> Vec<Process> {
    if cfg!(target_os = "linux") {
        let hertz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
        return names("/proc")
            .into_iter()
            .filter_map(|p| {
                let pid = p.file_name()?.to_str()?.parse().ok()?;
                let stat = fs::read_to_string(p.join("stat")).ok()?;
                // The name in parentheses can itself contain spaces.
                let f: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
                let ticks: f64 = f
                    .get(11..15)?
                    .iter()
                    .filter_map(|n| n.parse::<f64>().ok())
                    .sum();
                Some(Process {
                    pid,
                    parent: f[1].parse().ok()?,
                    group: f[2].parse().ok()?,
                    cpu: ticks / hertz,
                    memory: f.get(21)?.parse::<u64>().ok()? * page,
                    names: BTreeSet::new(),
                    simulator: false,
                })
            })
            .collect();
    }
    listed(&capture(
        "ps",
        &["-A", "-S", "-ww", "-o", "pid=,ppid=,pgid=,rss=,time=,args="],
    ))
}
fn listed(text: &str) -> Vec<Process> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            Some(Process {
                pid: f.first()?.parse().ok()?,
                parent: f.get(1)?.parse().ok()?,
                group: f.get(2)?.parse().ok()?,
                memory: f.get(3)?.parse::<u64>().ok()? * 1024,
                cpu: clock(f.get(4)?)?,
                names: identifiers(line),
                simulator: f.get(5).is_some_and(|s| s.ends_with("launchd_sim")),
            })
        })
        .collect()
}
/// The first processes of the simulators that these processes name. macOS starts a
/// simulator for them, outside their own tree, so nothing else tells whose it is.
fn simulators(table: &[Process], ours: &BTreeSet<i32>, known: &mut BTreeSet<String>) -> Vec<i32> {
    for p in table.iter().filter(|p| ours.contains(&p.pid)) {
        known.extend(p.names.iter().cloned());
    }
    table
        .iter()
        .filter(|p| p.simulator && !p.names.is_disjoint(known))
        .map(|p| p.pid)
        .collect()
}
fn cpu(table: &[Process], pids: &BTreeSet<i32>) -> f64 {
    table
        .iter()
        .filter(|p| pids.contains(&p.pid))
        .map(|p| p.cpu)
        .sum()
}
fn rows(table: &[Process]) -> Vec<(i32, i32, i32)> {
    table.iter().map(|p| (p.pid, p.parent, p.group)).collect()
}
/// What the simulators of one job have used, by looking now and then.
#[derive(Default)]
pub struct Simulators {
    known: BTreeSet<String>,
    /// Those that ran before the job did, and what they had used by then
    before: Option<Map<i32, f64>>,
    used: Map<i32, f64>,
}
impl Simulators {
    pub fn look(&mut self, leader: i32) {
        let table = processes();
        // Without an answer there is nothing to compare with.
        if !table.is_empty() {
            self.add(&table, leader)
        }
    }
    fn add(&mut self, table: &[Process], leader: i32) {
        let rows = rows(table);
        let all = |pid| cpu(table, &process::members(&rows, pid));
        self.before.get_or_insert_with(|| {
            table
                .iter()
                .filter(|p| p.simulator)
                .map(|p| (p.pid, all(p.pid)))
                .collect()
        });
        let ours = process::members(&rows, leader);
        for pid in simulators(table, &ours, &mut self.known) {
            let used = self.used.entry(pid).or_default();
            *used = used.max(all(pid));
        }
    }
    /// How many there were, and their CPU time in milliseconds.
    pub fn total(&self) -> (u32, u64) {
        let before = |pid| self.before.as_ref().and_then(|b| b.get(pid)).unwrap_or(&0.);
        let cpu: f64 = self
            .used
            .iter()
            .map(|(pid, used)| (used - before(pid)).max(0.))
            .sum();
        (self.used.len() as u32, (cpu * 1000.) as u64)
    }
}
fn usage(base: &Path, seen: &mut Map<String, Simulators>) -> Map<String, (f64, Usage)> {
    let marks = marks(base);
    seen.retain(|key, _| marks.iter().any(|(k, _)| k == key));
    if marks.is_empty() {
        return Map::new();
    }
    let table = processes();
    let rows = rows(&table);
    marks
        .into_iter()
        .map(|(key, mark)| {
            let ours: BTreeSet<i32> = process::members(&rows, mark.leader);
            let mut cpu = 0.;
            let mut sum = Usage {
                paused_for: mark.paused_for,
                ..Default::default()
            };
            for p in table.iter().filter(|p| ours.contains(&p.pid)) {
                cpu += p.cpu;
                sum.memory_bytes += p.memory;
                sum.processes += 1;
            }
            let own = seen.entry(key.clone()).or_default();
            own.add(&table, mark.leader);
            cpu += own.total().1 as f64 / 1000.;
            (key, (cpu, sum))
        })
        .collect()
}

/// What doesn't change while the machine is up.
#[derive(Clone, Default)]
struct Fixed {
    system: System,
    model: Option<String>,
    performance: Option<u64>,
    efficiency: Option<u64>,
    memory: Option<u64>,
    /// macOS: which interface is what
    ports: String,
}
impl Fixed {
    fn new() -> Self {
        let mut f = Self {
            system: System {
                os: env::consts::OS.into(),
                architecture: env::consts::ARCH.into(),
                cfleet_version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
            ..Default::default()
        };
        if cfg!(target_os = "macos") {
            let sys = |k: &str| {
                Some(capture("sysctl", &["-n", k]).trim().to_owned()).filter(|s| !s.is_empty())
            };
            let number = |k: &str| sys(k)?.parse().ok();
            f.system.os_name = Some("macOS".into());
            f.system.os_version = Some(capture("sw_vers", &["-productVersion"]).trim().to_owned())
                .filter(|s| !s.is_empty());
            f.system.booted_at = sys("kern.boottime").and_then(|s| after_number(&s, "sec"));
            f.model = sys("machdep.cpu.brand_string");
            f.performance = number("hw.perflevel0.physicalcpu");
            f.efficiency = number("hw.perflevel1.physicalcpu");
            f.memory = number("hw.memsize");
            f.ports = capture("networksetup", &["-listallhardwareports"]);
        } else {
            let release = read("/etc/os-release").unwrap_or_default();
            let field = |k: &str| {
                release
                    .lines()
                    .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
                    .map(|v| v.trim_matches('"').to_owned())
            };
            f.system.os_name = field("NAME");
            f.system.os_version = field("VERSION_ID");
            f.system.booted_at = read("/proc/stat").and_then(|s| after_number(&s, "\nbtime"));
            f.model =
                read("/proc/cpuinfo").and_then(|s| after(&s, "model name").map(str::to_owned));
            f.memory = read("/proc/meminfo")
                .and_then(|s| after_number(&s, "MemTotal"))
                .map(|kb| kb * 1024);
        }
        f
    }
}

fn medium(interface: &str, ports: &str) -> &'static str {
    if cfg!(target_os = "macos") {
        let port = ports
            .split("\n\n")
            .find(|b| b.lines().any(|l| l == format!("Device: {interface}")))
            .and_then(|b| after(b, "Hardware Port"));
        return match port {
            Some("Wi-Fi") => "wifi",
            Some(p) if p.contains("Ethernet") || p.contains("LAN") => "ethernet",
            _ => "other",
        };
    }
    let dir = Path::new("/sys/class/net").join(interface);
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        "wifi"
    } else if dir.join("device").exists() {
        "ethernet"
    } else {
        "other"
    }
}
fn network(ports: &str) -> (Network, Option<(u64, u64)>) {
    let mut n = Network::default();
    if cfg!(target_os = "macos") {
        n.interface =
            after(&capture("route", &["-n", "get", "default"]), "interface").map(str::to_owned);
        let Some(name) = &n.interface else {
            return (n, None);
        };
        n.medium = Some(medium(name, ports).into());
        // The row of the link itself has no address on some interfaces.
        let table = capture("netstat", &["-ibn", "-I", name]);
        let count = table.lines().find(|l| l.contains("<Link#")).and_then(|l| {
            let f: Vec<&str> = l.split_whitespace().rev().collect();
            Some((f.get(4)?.parse().ok()?, f.get(1)?.parse().ok()?))
        });
        return (n, count);
    }
    n.interface = default_interface(&read("/proc/net/route").unwrap_or_default());
    let Some(name) = &n.interface else {
        return (n, None);
    };
    n.medium = Some(medium(name, ports).into());
    let dir = Path::new("/sys/class/net").join(name);
    // Wi-Fi and virtual interfaces say nothing or -1.
    n.link_mbps = read_number(dir.join("speed")).filter(|v| *v > 0);
    let stat = |k: &str| read_number(dir.join("statistics").join(k));
    let count = stat("rx_bytes").zip(stat("tx_bytes"));
    (n, count)
}
/// The default route with the lowest metric in /proc/net/route.
fn default_interface(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.len() > 7 && f[1] == "00000000" && f[7] == "00000000")
        .min_by_key(|f| f[6].parse::<u32>().unwrap_or(u32::MAX))
        .map(|f| f[0].to_owned())
}
/// "vpn" if the connection arrives through a tunnel, "direct" otherwise. The
/// addresses stay here.
fn route() -> Option<String> {
    let line = env::var("SSH_CONNECTION").ok()?;
    let ours: std::net::IpAddr = line.split(' ').nth(2)?.split('%').next()?.parse().ok()?;
    let name = interface_of(ours)?;
    let tunnel = [
        "utun",
        "tun",
        "tap",
        "wg",
        "tailscale",
        "ppp",
        "ipsec",
        "zt",
        "nebula",
    ]
    .iter()
    .any(|p| name.starts_with(p));
    Some(if tunnel { "vpn" } else { "direct" }.into())
}
fn interface_of(address: std::net::IpAddr) -> Option<String> {
    let address = address.to_canonical();
    let mut list = std::ptr::null_mut();
    let mut found = None;
    // The list is the system's, and is freed below. It has entries without address.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut next = list;
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            let Some(a) = entry.ifa_addr.as_ref() else {
                continue;
            };
            let here: std::net::IpAddr = match i32::from(a.sa_family) {
                libc::AF_INET => {
                    let a = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                    std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).into()
                }
                libc::AF_INET6 => {
                    let a = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                    std::net::Ipv6Addr::from(a.sin6_addr.s6_addr).into()
                }
                _ => continue,
            };
            if here == address {
                found = std::ffi::CStr::from_ptr(entry.ifa_name)
                    .to_str()
                    .ok()
                    .map(str::to_owned);
                break;
            }
        }
        libc::freeifaddrs(list);
    }
    found
}
fn memory(total: Option<u64>, available_percent: u32) -> Memory {
    let mut m = Memory {
        total_bytes: total,
        ..Default::default()
    };
    if cfg!(target_os = "macos") {
        // The kernel's own measure. "Free" pages alone are always few.
        m.available_bytes = total
            .filter(|_| available_percent > 0)
            .map(|t| t / 100 * u64::from(available_percent));
        let swap = capture("sysctl", &["-n", "vm.swapusage"]);
        let bytes = |k: &str| {
            let v = swap[swap.find(k)? + k.len()..].trim_start_matches([' ', '=']);
            let end = v.find('M')?;
            Some((v[..end].parse::<f64>().ok()? * 1048576.) as u64)
        };
        m.swap_total_bytes = bytes("total");
        m.swap_used_bytes = bytes("used");
    } else {
        let info = read("/proc/meminfo").unwrap_or_default();
        let bytes = |k: &str| after_number(&info, k).map(|kb| kb * 1024);
        m.available_bytes = bytes("MemAvailable");
        m.swap_total_bytes = bytes("SwapTotal");
        m.swap_used_bytes = m
            .swap_total_bytes
            .zip(bytes("SwapFree"))
            .map(|(t, f)| t.saturating_sub(f));
    }
    m.used_bytes = m
        .total_bytes
        .zip(m.available_bytes)
        .map(|(t, a)| t.saturating_sub(a));
    m.used_percent = m
        .used_bytes
        .zip(m.total_bytes)
        .and_then(|(u, t)| percent(u as f64, t as f64));
    m
}
fn disk(base: &Path) -> (Disk, Option<(u64, u64)>) {
    let place = base
        .ancestors()
        .find(|p| p.is_dir())
        .unwrap_or(Path::new("/"));
    let mut d = Disk::default();
    let text = capture("df", &["-Pk", &place.to_string_lossy()]);
    let row: Vec<&str> = text
        .lines()
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .collect();
    // The name of the device can have spaces, but the last columns are fixed.
    if let Some(i) = row
        .iter()
        .position(|w| w.ends_with('%'))
        .filter(|i| *i >= 3)
    {
        let bytes = |w: &str| w.parse::<u64>().ok().map(|kb| kb * 1024);
        d.total_bytes = bytes(row[i - 3]);
        d.available_bytes = bytes(row[i - 1]);
        // Volumes can share their space, so "used" of this one says too little.
        d.used_bytes = d
            .total_bytes
            .zip(d.available_bytes)
            .map(|(t, a)| t.saturating_sub(a));
        d.used_percent = d
            .used_bytes
            .zip(d.total_bytes)
            .and_then(|(u, t)| percent(u as f64, t as f64));
    }
    let count = if cfg!(target_os = "macos") {
        let text = capture(
            "ioreg",
            &["-r", "-c", "IOBlockStorageDriver", "-d", "1", "-w0"],
        );
        let sum = |k: &str| {
            text.lines()
                .filter(|l| l.contains("\"Statistics\""))
                .filter_map(|l| after_number(l, k))
                .reduce(|a, b| a + b)
        };
        sum("\"Bytes (Read)\"").zip(sum("\"Bytes (Write)\""))
    } else {
        // Whole drives only: the others are made of these.
        names("/sys/block")
            .iter()
            .filter(|p| p.join("device").exists())
            .filter_map(|p| {
                let s = read(p.join("stat"))?;
                let f: Vec<u64> = s
                    .split_whitespace()
                    .filter_map(|n| n.parse().ok())
                    .collect();
                Some((f.get(2)? * 512, f.get(6)? * 512))
            })
            .reduce(|a, b| (a.0 + b.0, a.1 + b.1))
    };
    (d, count)
}
fn power(lid: bool) -> Power {
    if cfg!(target_os = "macos") {
        mac_power(&capture("pmset", &["-g", "batt"]), lid)
    } else {
        linux_power(Path::new("/sys/class/power_supply"))
    }
}
fn mac_power(text: &str, lid: bool) -> Power {
    let mut p = Power::default();
    if text.contains("Battery Power") {
        p.source = Some("battery".into())
    } else if text.contains("AC Power") {
        p.source = Some("mains".into())
    }
    if let Some(line) = text.lines().find(|l| l.contains("InternalBattery")) {
        p.lid_closed = Some(lid);
        p.battery_percent = line.split('%').next().and_then(|s| {
            let n = s.rsplit(|c: char| !c.is_ascii_digit()).next()?;
            n.parse().ok()
        });
        p.charging = Some(line.contains("; charging"));
        p.battery_seconds_left = line
            .contains("discharging")
            .then(|| {
                let (h, m) = line
                    .split(" remaining")
                    .next()?
                    .rsplit(' ')
                    .next()?
                    .split_once(':')?;
                Some(h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60)
            })
            .flatten()
            .filter(|n| *n > 0);
    }
    p
}
fn linux_power(dir: &Path) -> Power {
    let supplies = names(dir);
    let kind = |p: &Path, k: &str| read(p.join("type")).is_some_and(|t| t == k);
    // The battery of a mouse or keyboard has the scope Device.
    let battery = supplies
        .iter()
        .find(|p| kind(p, "Battery") && read(p.join("scope")).is_none_or(|s| s != "Device"));
    let Some(b) = battery else {
        // Without a battery it can only be on mains.
        return Power {
            source: Some("mains".into()),
            ..Default::default()
        };
    };
    let status = read(b.join("status")).unwrap_or_default();
    let left = |now: &str, rate: &str| {
        let r = read_number(b.join(rate)).filter(|r| *r > 0)?;
        Some(read_number(b.join(now))? * 3600 / r)
    };
    let on_battery = status == "Discharging";
    Power {
        source: Some(if on_battery { "battery" } else { "mains" }.into()),
        battery_percent: read_number(b.join("capacity")),
        charging: Some(status == "Charging"),
        battery_seconds_left: on_battery
            .then(|| left("energy_now", "power_now").or_else(|| left("charge_now", "current_now")))
            .flatten(),
        lid_closed: names("/proc/acpi/button/lid")
            .first()
            .and_then(|p| read(p.join("state")))
            .map(|s| s.contains("closed")),
    }
}
fn thermal(heat: u32) -> Thermal {
    if cfg!(target_os = "macos") {
        return Thermal {
            cpu_celsius: None,
            pressure: ["nominal", "moderate", "heavy", "trapping", "sleeping"]
                .get(heat as usize)
                .map(|s| (*s).into()),
        };
    }
    let chip = names("/sys/class/hwmon").into_iter().find(|p| {
        read(p.join("name")).is_some_and(|n| {
            ["k10temp", "coretemp", "zenpower", "cpu_thermal"].contains(&n.as_str())
        })
    });
    let zone = || {
        names("/sys/class/thermal")
            .into_iter()
            .find(|p| {
                read(p.join("type")).is_some_and(|t| t == "x86_pkg_temp" || t.starts_with("cpu"))
            })
            .and_then(|p| read_number(p.join("temp")))
    };
    Thermal {
        cpu_celsius: chip
            .and_then(|p| read_number(p.join("temp1_input")))
            .or_else(zone)
            .map(|n| round(n as f64 / 1000., 1)),
        pressure: None,
    }
}
fn gpus() -> Vec<Gpu> {
    if cfg!(target_os = "macos") {
        return mac_gpus(&capture(
            "ioreg",
            &["-r", "-c", "IOAccelerator", "-d", "1", "-w0"],
        ));
    }
    let mut all = nvidia(&capture(
        "nvidia-smi",
        &[
            "--query-gpu=name,utilization.gpu,memory.total,memory.used,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ],
    ));
    for card in names("/sys/class/drm") {
        let dir = card.join("device");
        let Some(used) = read_number(dir.join("gpu_busy_percent")) else {
            continue;
        };
        // A connector such as card0-HDMI-A-1 leads back to its card.
        if card.file_name().is_none_or(|n| {
            !n.to_string_lossy().starts_with("card") || n.to_string_lossy().contains('-')
        }) {
            continue;
        }
        let sensor = names(dir.join("hwmon")).into_iter().next();
        let from = |k: &str| sensor.as_ref().and_then(|p| read_number(p.join(k)));
        all.push(Gpu {
            name: read(dir.join("product_name")).or(Some("AMD graphics".into())),
            used_percent: Some(used as f64),
            memory_total_bytes: read_number(dir.join("mem_info_vram_total")),
            memory_used_bytes: read_number(dir.join("mem_info_vram_used")),
            celsius: from("temp1_input").map(|n| n as f64 / 1000.),
            watts: from("power1_average")
                .or_else(|| from("power1_input"))
                .map(|n| round(n as f64 / 1e6, 1)),
            ..Default::default()
        });
    }
    all
}
fn mac_gpus(text: &str) -> Vec<Gpu> {
    text.split("+-o ")
        .skip(1)
        .map(|t| Gpu {
            name: after(t, "\"model\"").map(str::to_owned),
            cores: after_number(t, "\"gpu-core-count\""),
            used_percent: after_number(t, "\"Device Utilization %\"").map(|n| n as f64),
            // It shares the machine's memory, so there is no total of its own.
            memory_used_bytes: after_number(t, "\"In use system memory\""),
            driver_restarts: after_number(t, "\"recoveryCount\""),
            ..Default::default()
        })
        .collect()
}
fn nvidia(text: &str) -> Vec<Gpu> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(',').map(str::trim).collect();
            // Unsupported values read "[N/A]".
            let n = |i: usize| f.get(i).and_then(|s| s.parse::<f64>().ok());
            let mb = |i: usize| n(i).map(|v| (v * 1048576.) as u64);
            (f.len() == 6).then(|| Gpu {
                name: Some(f[0].into()),
                used_percent: n(1),
                memory_total_bytes: mb(2),
                memory_used_bytes: mb(3),
                celsius: n(4),
                watts: n(5),
                ..Default::default()
            })
        })
        .collect()
}

pub struct Sampler {
    base: PathBuf,
    fixed: Fixed,
    old: Counters,
    simulators: Map<String, Simulators>,
}
impl Sampler {
    /// `base`: where cfleet keeps its files on this machine.
    pub fn new(base: PathBuf) -> Self {
        Self {
            base,
            fixed: Fixed::new(),
            old: Counters::default(),
            simulators: Map::new(),
        }
    }
    /// Rates cover the time since the last call, or half a second for the first.
    pub fn sample(&mut self, limits: &limits::Limits) -> Vitals {
        if self.old.at.is_none() {
            let jobs = usage(&self.base, &mut self.simulators);
            self.old = self.count(network(&self.fixed.ports).1, disk(&self.base).1, &jobs);
            thread::sleep(Duration::from_millis(500));
            // macOS repeats an old answer for up to a second if it is asked often.
            let wait = Instant::now();
            while self.old.cpu.is_some()
                && cpu_ticks() == self.old.cpu
                && wait.elapsed() < Duration::from_millis(1500)
            {
                thread::sleep(Duration::from_millis(100));
            }
        }
        // Ask for what the machine's own rules may leave out.
        let mut reading = limits::Reading::observe(&limits::Limits {
            min_memory_percent: limits.min_memory_percent.max(1),
            min_disk_gb: limits.min_disk_gb.max(1),
            max_restarts: limits.max_restarts.or(Some(u32::MAX)),
            ..limits.clone()
        });
        let (mut net, net_count) = network(&self.fixed.ports);
        let (mut disk, disk_count) = disk(&self.base);
        // Of the folder the jobs use, wherever this process was started.
        reading.disk = disk.available_bytes.map_or(reading.disk, |n| n >> 30);
        let jobs = usage(&self.base, &mut self.simulators);
        let new = self.count(net_count, disk_count, &jobs);
        let secs = new
            .at
            .zip(self.old.at)
            .map_or(0., |(b, a)| b.duration_since(a).as_secs_f64());
        (net.received_bytes_per_second, net.sent_bytes_per_second) =
            rate(self.old.network, new.network, secs);
        (disk.read_bytes_per_second, disk.written_bytes_per_second) =
            rate(self.old.disk, new.disk, secs);
        let cores = thread::available_parallelism().map_or(1, |n| n.get()) as u64;
        let cores = u64::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) })
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(cores);
        let busy = self.old.cpu.zip(new.cpu).and_then(|(a, b)| {
            let total = b.1.checked_sub(a.1).filter(|n| *n > 0)?;
            Some(b.0.saturating_sub(a.0) as f64 / total as f64)
        });
        let mut load = [0f64; 3];
        let load = (unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } == 3).then_some(load);
        let jobs = jobs
            .into_iter()
            .map(|(key, (cpu, mut u))| {
                u.used_cores = self
                    .old
                    .jobs
                    .get(&key)
                    .filter(|_| secs > 0.)
                    .map(|old| round((cpu - old).max(0.) / secs, 2));
                (key, u)
            })
            .collect();
        self.old = new;
        let idle = (reading.idle != u64::MAX && cfg!(target_os = "macos")).then_some(reading.idle);
        Vitals {
            cpu: Cpu {
                model: self.fixed.model.clone(),
                cores,
                performance_cores: self.fixed.performance,
                efficiency_cores: self.fixed.efficiency,
                used_cores: busy.map(|b| round(b * cores as f64, 2)),
                used_percent: busy.map(|b| round(b * 100., 1)),
                load_1m: load.map(|l| round(l[0], 2)),
                load_5m: load.map(|l| round(l[1], 2)),
                load_15m: load.map(|l| round(l[2], 2)),
            },
            memory: memory(self.fixed.memory, reading.memory),
            disk,
            network: net,
            power: power(reading.lid),
            thermal: thermal(reading.heat),
            gpus: gpus(),
            owner: Owner {
                present: idle.map(|s| s < limits.away_secs.unwrap_or(600)),
                idle_seconds: idle,
            },
            route: route(),
            window_seconds: round(secs, 1),
            jobs,
            reading,
            system: self.fixed.system.clone(),
        }
    }
    fn count(
        &self,
        network: Option<(u64, u64)>,
        disk: Option<(u64, u64)>,
        jobs: &Map<String, (f64, Usage)>,
    ) -> Counters {
        Counters {
            at: Some(Instant::now()),
            cpu: cpu_ticks(),
            network,
            disk,
            jobs: jobs.iter().map(|(k, v)| (k.clone(), v.0)).collect(),
        }
    }
}
/// The other end of `Remote` in serve.rs. It ends when its input does.
pub fn answer() -> Result<i32> {
    let base = PathBuf::from(env::var_os("HOME").context("no HOME")?).join(".cache/cfleet");
    let mut sampler = Sampler::new(base);
    let mut out = std::io::stdout();
    let mut questions = std::io::BufReader::new(std::io::stdin());
    // Nobody asked for ten minutes: the other side is gone without a word.
    loop {
        let mut input = libc::pollfd {
            fd: std::io::stdin().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if questions.buffer().is_empty() && unsafe { libc::poll(&mut input, 1, 600_000) } <= 0 {
            return Ok(0);
        }
        let mut line = String::new();
        if questions.read_line(&mut line)? == 0 {
            return Ok(0);
        }
        if line.trim() == "ping" {
            writeln!(out, "pong")?;
        } else {
            let limits: limits::Limits = serde_json::from_str(&line)?;
            writeln!(out, "{}", serde_json::to_string(&sampler.sample(&limits))?)?;
        }
        out.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn power_supplies() {
        let p = mac_power(
            "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=29884515)\t84%; discharging; 7:49 remaining present: true\n",
            true,
        );
        assert_eq!(p.source.as_deref(), Some("battery"));
        assert_eq!(
            (
                p.battery_percent,
                p.charging,
                p.battery_seconds_left,
                p.lid_closed
            ),
            (Some(84), Some(false), Some(28140), Some(true))
        );
        let p = mac_power(
            "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t61%; charging; 1:02 remaining present: true\n",
            false,
        );
        assert_eq!((p.charging, p.battery_seconds_left), (Some(true), None));
        // A desktop has no battery, and no lid.
        let p = mac_power("Now drawing from 'AC Power'\n", false);
        assert_eq!(p.source.as_deref(), Some("mains"));
        assert_eq!((p.battery_percent, p.lid_closed), (None, None));
        assert_eq!(mac_power("", false).source, None);

        let t = tempfile::tempdir().unwrap();
        let put = |n: &str, k: &str, v: &str| {
            fs::create_dir_all(t.path().join(n)).unwrap();
            fs::write(t.path().join(n).join(k), v).unwrap();
        };
        put("mouse", "type", "Battery\n");
        put("mouse", "scope", "Device\n");
        assert_eq!(linux_power(t.path()).source.as_deref(), Some("mains"));
        for (k, v) in [
            ("type", "Battery\n"),
            ("status", "Discharging\n"),
            ("capacity", "40\n"),
            ("energy_now", "20000000\n"),
            ("power_now", "10000000\n"),
        ] {
            put("BAT0", k, v);
        }
        let p = linux_power(t.path());
        assert_eq!(p.source.as_deref(), Some("battery"));
        assert_eq!(
            (p.battery_percent, p.battery_seconds_left),
            (Some(40), Some(7200))
        );
    }
    #[test]
    fn graphics_cards() {
        let g = nvidia(
            "NVIDIA GeForce RTX 4080, 37, 16376, 1024, 61, 143.20\nTesla, [N/A], 100, 1, 30, [N/A]\n",
        );
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].used_percent, g[0].watts), (Some(37.), Some(143.2)));
        assert_eq!(g[0].memory_used_bytes, Some(1 << 30));
        assert_eq!((g[1].used_percent, g[1].watts), (None, None));
        let g = mac_gpus(
            "+-o AGXAcceleratorG16X  <class AGXAcceleratorG16X>\n    {\n      \"model\" = \"Apple M4 Pro\"\n      \"gpu-core-count\" = 16\n      \"PerformanceStatistics\" = {\"In use system memory (driver)\"=0,\"Device Utilization %\"=36,\"In use system memory\"=936656896,\"recoveryCount\"=23}\n",
        );
        assert_eq!(g[0].name.as_deref(), Some("Apple M4 Pro"));
        assert_eq!(
            (g[0].cores, g[0].used_percent, g[0].driver_restarts),
            (Some(16), Some(36.), Some(23))
        );
        assert_eq!(g[0].memory_used_bytes, Some(936656896));
    }
    #[test]
    fn rates_and_routes() {
        assert_eq!(
            rate(Some((100, 5)), Some((300, 5)), 2.),
            (Some(100.), Some(0.))
        );
        // Another interface, or a counter that began again.
        assert_eq!(rate(Some((100, 5)), Some((50, 6)), 1.), (None, Some(1.)));
        assert_eq!(rate(None, Some((1, 1)), 1.), (None, None));
        assert_eq!(clock("310:21.48"), Some(18621.48));
        assert_eq!(clock("1:00:00"), Some(3600.));
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
            wlan0\t00000000\t01\t0003\t0\t0\t600\t00000000\n\
            eth0\t00000000\t01\t0003\t0\t0\t100\t00000000\n\
            eth0\t0044A8C0\t00\t0001\t0\t0\t10\t00FFFFFF\n";
        assert_eq!(default_interface(table).as_deref(), Some("eth0"));
        assert!(
            interface_of("127.0.0.1".parse().unwrap())
                .unwrap()
                .starts_with("lo")
        );
    }
    #[test]
    fn a_job_answers_for_its_simulators() {
        const OURS: &str = "1230571E-04B1-44E0-8336-5C59BB7A18A1";
        const THEIRS: &str = "9930571E-04B1-44E0-8336-5C59BB7A18A2";
        let table = |tool: &str, ours: &str, theirs: &str| {
            listed(&format!(
                "900010 1 900010 10 0:01.00 sh -c test\n\
                 900011 900010 900010 10 0:02.00 {tool}\n\
                 900020 1 900020 10 {ours} launchd_sim /d/Devices/{OURS}/data/x.plist\n\
                 900021 900020 900021 10 0:03.00 /Applications/App\n\
                 900030 1 900030 10 {theirs} launchd_sim /d/Devices/{THEIRS}/data/x.plist\n"
            ))
        };
        let named = format!("xcodebuild -destination id={}", OURS.to_lowercase());
        // It ran before the job did, and had used 10 + 3 seconds.
        let mut s = Simulators::default();
        s.add(&table("sleep 1", "0:10.00", "0:50.00"), 900010);
        assert_eq!(s.total(), (0, 0));
        s.add(&table(&named, "0:14.00", "1:50.00"), 900010);
        assert_eq!(s.total(), (1, 4000));
        // Named once is enough, and what was used stays used after it stops.
        s.add(&table("sleep 1", "0:16.00", "1:50.00"), 900010);
        s.add(&[], 900010);
        assert_eq!(s.total(), (1, 6000));
        // One that starts during the job counts from its start.
        let mut s = Simulators::default();
        s.add(&[], 900010);
        s.add(&table(&named, "0:14.00", "0:50.00"), 900010);
        assert_eq!(s.total(), (1, 17000));
    }
    #[test]
    fn this_machine_answers_and_a_job_is_told_apart() {
        let t = tempfile::tempdir().unwrap();
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .process_group(0)
            .spawn()
            .unwrap();
        let mark = Mark::new(t.path(), "job-1", child.id() as i32).unwrap();
        fs::write(t.path().join("running/left-over"), "{}").unwrap();
        let mut s = Sampler::new(t.path().into());
        let v = s.sample(&Default::default());
        mark.paused(Some("the charger"));
        let again = s.sample(&Default::default());
        drop(mark);
        let _ = child.kill();
        let _ = child.wait();
        assert!(v.cpu.cores > 0 && v.cpu.used_cores.is_some_and(|n| n > 0.));
        assert!(v.memory.total_bytes > v.memory.used_bytes);
        assert!(v.disk.total_bytes > v.disk.available_bytes);
        assert!(v.system.booted_at.is_some() && v.system.os_version.is_some());
        assert_eq!(v.jobs.keys().collect::<Vec<_>>(), ["job-1"]);
        let job = &v.jobs["job-1"];
        assert!(job.used_cores.is_some_and(|n| n > 0.) && job.memory_bytes > 0);
        assert_eq!(job.processes, 1);
        assert_eq!(
            again.jobs["job-1"].paused_for.as_deref(),
            Some("the charger")
        );
        assert_eq!(fs::read_dir(t.path().join("running")).unwrap().count(), 0);
    }
}
