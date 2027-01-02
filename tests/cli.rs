use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
const BIN: &str = env!("CARGO_BIN_EXE_cfleet");

struct Lab {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    project: PathBuf,
}
impl Lab {
    fn new() -> Self {
        let tmp = tempfile::tempdir_in(Path::new(BIN).parent().unwrap()).unwrap();
        let dir = tmp.path().to_owned();
        let project = dir.join("work");
        for path in [
            &project,
            &dir.join("bin"),
            &dir.join("remote"),
            &dir.join("user"),
        ] {
            fs::create_dir(path).unwrap()
        }
        // No network fallback. rsync invokes this same shim as its remote shell.
        let ssh = dir.join("bin/ssh");
        fs::write(
            &ssh,
            r#"#!/bin/sh
set -eu
if [ "$1" = -V ]; then exit 0; fi
while [ "$1" = -o ]; do shift 2; done
case "$1" in
    fixture) export HOME="$LAB/remote";;
    second) export HOME="$LAB/second-worker";;
    *) exit 97;;
esac
shift
cd "$HOME"
echo "$*" >> "$LAB/transport"
test ! -f "$LAB/offline" || exit 255
case "$*" in
  "uname -sm") if test -f "$LAB/platform"; then cat "$LAB/platform"; exit 0; fi;;
  *__worker*)
    test ! -f "$LAB/disconnect" || exit 255
    if test -f "$LAB/drop"; then
      {
        IFS= read -r request
        IFS= read -r pulse
        printf '%s\n%s\n' "$request" "$pulse"
        n=0
        while test ! -f "$LAB/running" && test $n -lt 150; do
          sleep .05
          n=$((n+1))
        done
        test -f "$LAB/reconnect" || touch "$LAB/offline"
      } | sh -c "$*" || :
      exit 255
    fi;;
  *__vitals*) echo $$ > "$LAB/session";;
  *--sender*) test ! -f "$LAB/block-fetch" || exit 255;;
esac
exec sh -c "$*"
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
        // A laptop running this suite may be on battery or in use.
        // The policy tests supply explicit readings for those cases.
        for (name, value) in [
            ("pmset", "AC Power"),
            ("ioreg", "HIDIdleTime = 900000000000"),
            ("memory_pressure", "free percentage: 75%"),
            ("notifyutil", "0"),
        ] {
            let path = dir.join("bin").join(name);
            fs::write(&path, format!("#!/bin/sh\necho '{value}'\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let l = Self {
            _tmp: tmp,
            dir,
            project,
        };
        l.ok(&["init"]);
        l.ok(&["init", "--project"]);
        // The tests count on four threads, whatever this host has.
        let pool = l.dir.join("state/machines.toml");
        fs::write(
            pool,
            format!(
                // Most tests are about the order, whatever this host's load.
                "by_speed=false\nlocal = \"local\"\n\n[machine.local]\nos = {:?}\nthreads = 4\nslots = 2\n",
                std::env::consts::OS
            ),
        )
        .unwrap();
        l
    }
    fn cmd(&self, a: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.env_clear()
            .env("HOME", self.dir.join("user"))
            .env("LAB", &self.dir)
            .env(
                "PATH",
                format!(
                    "{}/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                    self.dir.display()
                ),
            )
            .env("CFLEET_HOME", self.dir.join("state"))
            .env("T3CODE_THREAD_ID", "owner-id")
            .current_dir(&self.project)
            .args(a);
        c
    }
    fn ok(&self, a: &[&str]) -> String {
        let o = self.cmd(a).output().unwrap();
        success(o)
    }
    fn json(&self, a: &[&str]) -> Value {
        let mut args = a.to_vec();
        if !args.contains(&"--json") {
            args.push("--json")
        }
        serde_json::from_str(&self.ok(&args)).unwrap()
    }
    fn git(&self, args: &[&str]) {
        success(
            Command::new("git")
                .env_clear()
                .env("HOME", &self.dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&self.project)
                .output()
                .unwrap(),
        );
    }
    fn worker(&self) {
        self.worker_os(std::env::consts::OS)
    }
    fn worker_os(&self, os: &str) {
        fs::write(self.project.join("cfleet.toml"), "name='work'\nlinux='.'\n").unwrap();
        let p = self.dir.join("state/machines.toml");
        let mut cfg = fs::read_to_string(&p).unwrap();
        cfg.push_str(&format!(
            "\n[machine.helper]\nssh='fixture'\nos='{}'\nthreads=3\nhas=['render']\norder=-1\n",
            os
        ));
        fs::write(p, cfg).unwrap();
    }
    /// Two workers of one order, helper and second, with room for two jobs each.
    fn second(&self) -> (PathBuf, String) {
        self.worker();
        let p = self.dir.join("state/machines.toml");
        let cfg = fs::read_to_string(&p).unwrap();
        let cfg = format!(
            "{cfg}\n[machine.second]\nssh='second'\nos='{}'\nthreads=3\norder=-1\n",
            std::env::consts::OS
        )
        .replace("threads=3", "threads=3\nslots=2");
        fs::write(&p, &cfg).unwrap();
        fs::create_dir(self.dir.join("second-worker")).unwrap();
        (p, cfg)
    }
    fn start(&self, a: &[&str]) -> Running {
        Running(
            self.cmd(a)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
    fn until(&self, mut f: impl FnMut() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "timed out: {}",
                self.ok(&["status"])
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Running {
    fn code(mut self) -> i32 {
        let t = Instant::now();
        loop {
            if let Some(s) = self.0.try_wait().unwrap() {
                return s.code().unwrap();
            }
            assert!(t.elapsed() < Duration::from_secs(15), "job hung");
            thread::sleep(Duration::from_millis(40));
        }
    }
}
fn success(o: Output) -> String {
    assert!(
        o.status.success(),
        "{:?}: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}
#[test]
fn another_project_file_and_kept_errors() {
    let l = Lab::new();
    let settings = l.dir.join("state/machines.toml");
    fs::rename(l.project.join("cfleet.toml"), l.project.join("old.toml")).unwrap();
    assert!(!l.cmd(&["lane", "x"]).output().unwrap().status.success());
    assert!(
        !l.cmd(&["run", "x", "--no-such-option", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let kept = fs::read_to_string(settings.with_file_name("errors.jsonl")).unwrap();
    let kept: Vec<Value> = kept
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(kept.len(), 2);
    assert!(
        kept[0]["message"]
            .as_str()
            .unwrap()
            .contains("no cfleet.toml")
    );
    assert!(
        kept[1]["message"]
            .as_str()
            .unwrap()
            .contains("--no-such-option")
    );
    let old = fs::read_to_string(&settings).unwrap();
    fs::write(&settings, format!("project_file = 'old.toml'\n{old}")).unwrap();
    assert!(l.cmd(&["lane", "x"]).output().unwrap().status.success());
    fs::write(l.project.join("cfleet.toml"), "name = 5").unwrap();
    assert!(!l.cmd(&["lane", "x"]).output().unwrap().status.success());
}
#[test]
fn isolated_initialization() {
    let l = Lab::new();
    l.ok(&["doctor"]);
    assert!(!l.cmd(&["init"]).output().unwrap().status.success());
    assert!(!l.dir.join("transport").exists());
    assert_eq!(fs::read_dir(l.dir.join("user")).unwrap().count(), 0);
    assert_eq!(
        l.ok(&[
            "here",
            "-t",
            "9",
            "--",
            "sh",
            "-c",
            "echo {threads}:$CFLEET_MACHINE:$CFLEET_THREADS"
        ])
        .trim(),
        "4:local:4"
    );
}
#[test]
fn local_snapshot_and_changed_results() {
    let l = Lab::new();
    fs::write(l.project.join("input"), "before").unwrap();
    fs::write(l.project.join(".env.prod"), "private").unwrap();
    fs::write(l.project.join("Auth.P12"), "private").unwrap();
    l.ok(&["run","build","--env","X=a b","test ! -e .env.prod && test ! -e Auth.P12 && mkdir -p out && cp input out/file && echo after > input && echo \"$X\" > out/env"]);
    assert_eq!(
        fs::read_to_string(l.project.join("input")).unwrap(),
        "before"
    );
    assert_eq!(
        fs::read_to_string(l.project.join("out/build/env")).unwrap(),
        "a b\n"
    );
    fs::remove_file(l.project.join("out/build/file")).unwrap();
    l.ok(&["run", "build", "true"]);
    assert!(!l.project.join("out/build/file").exists());
    l.ok(&["run", "build", "--fetch", "all", "true"]);
    assert_eq!(
        fs::read_to_string(l.project.join("out/build/file")).unwrap(),
        "before"
    );
}
#[test]
fn eligibility_and_soft_avoid() {
    let l = Lab::new();
    l.worker();
    let plan = || l.json(&["where", "run", "test", "true", "--json"]);
    assert_eq!(plan()["machine"], "helper");
    l.ok(&["avoid", "helper", "--why", "busy"]);
    assert_eq!(plan()["machine"], "local");
    assert_eq!(
        l.json(&["where", "run", "test", "--needs", "render", "true"])["machine"],
        "helper"
    );
    assert_eq!(
        l.json(&[
            "where",
            "run",
            "test",
            "--on",
            "helper",
            "--why",
            "benchmark",
            "true"
        ])["machine"],
        "helper"
    );
    let pinned = l
        .cmd(&["run", "test", "--on", "local", "true"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&pinned.stderr).contains("--why"));
    success(pinned);
    fs::write(
        l.project.join("cfleet.toml"),
        "name='second'\nlinux='.'\n[only]\nlocal='deploy'\n",
    )
    .unwrap();
    assert_eq!(plan()["machine"], "helper");
    assert_eq!(
        l.json(&["where", "run", "test", "deploy"])["machine"],
        "local"
    );
    assert!(!l.dir.join("transport").exists());
}
#[test]
fn any_tool_can_say_who_runs_a_job() {
    let l = Lab::new();
    let who = |args: &[&str], name: Option<&str>| {
        let mut c = l.cmd(args);
        if let Some(name) = name {
            c.env("CFLEET_WHO", name);
        }
        success(c.output().unwrap());
        l.api("history?hours=1")["runs"][0]["submitted_by"].clone()
    };
    let here = ["here", "--", "true"];
    let run = ["run", "a", "true"];
    for job in [&here[..], &run[..]] {
        assert_eq!(who(job, Some("nightly build")), "nightly build");
        assert_eq!(who(job, None), "owner-id", "a session it knows");
        assert_eq!(who(job, Some("")), Value::Null);
    }
    assert_eq!(
        who(&["here", "--who", "me", "--", "true"], Some("nightly")),
        "me"
    );
    assert_eq!(who(&["run", "a", "--who", "me", "true"], None), "me");
    let o = l.cmd(&["run", "a", "--who", "two\nlines", "true"]).output();
    assert!(!o.unwrap().status.success());
}
#[test]
fn mine_clears_free_and_stops_here() {
    let l = Lab::new();
    l.ok(&["free", "local"]);
    let j = l.start(&["here", "--", "sh", "-c", "touch running; exec sleep 30"]);
    l.until(|| l.project.join("running").exists());
    let m = l.json(&["mine", "local", "--in", "1s", "--json"]);
    assert_eq!(m["jobs"][0]["who"], "owner-id");
    assert_eq!(
        l.json(&["status", "--json"])["machines"][0]["preferred"],
        false
    );
    assert_eq!(j.code(), 250);
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(l.json(&["status", "--json"])["jobs"], serde_json::json!([]));
}
#[test]
fn release_cancels_deadline() {
    let l = Lab::new();
    let j = l.start(&[
        "here",
        "--",
        "sh",
        "-c",
        "touch alive; while ! test -e finish; do sleep .05; done",
    ]);
    l.until(|| l.project.join("alive").exists());
    l.ok(&["mine", "local", "--in", "1s"]);
    l.ok(&["mine", "local", "--off"]);
    thread::sleep(Duration::from_millis(1100));
    fs::write(l.project.join("finish"), "").unwrap();
    assert_eq!(j.code(), 0);
}
#[test]
fn worker_upload_exit_codes_and_cache() {
    let l = Lab::new();
    l.worker();
    l.ok(&[
        "run",
        "build",
        "mkdir -p out; echo $CFLEET_MACHINE-{threads} > out/name",
    ]);
    assert_eq!(
        fs::read_to_string(l.project.join("out/build/name")).unwrap(),
        "helper-3\n"
    );
    for code in [250, 255] {
        let o = l
            .cmd(&["run", "build", &format!("exit {code}")])
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let log = l.json(&["ledger", "--ends", "--jobs", "--json"]);
    assert_eq!(log["ends"]["failed"], 2);
    assert_eq!(log["jobs"][0]["machine"], "helper");
    assert_eq!(
        fs::read_to_string(l.dir.join("transport"))
            .unwrap()
            .matches("chmod 700")
            .count(),
        1
    );
}
#[test]
fn offline_fallback() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(
        l.ok(&["run", "one", "echo $CFLEET_MACHINE"]).trim(),
        "local"
    );
    // Nothing ran on the machine that didn't answer, so only one attempt counts.
    let ledger = l.json(&["ledger", "--ends"]);
    assert_eq!(ledger["attempts"], 1);
    assert_eq!(ledger["ends"]["passed"], 1);
    assert_eq!(l.json(&["ledger", "--jobs"])["jobs"][0]["attempt"], 1);
    let path = l.dir.join("state/machines.toml");
    fs::write(
        &path,
        format!(
            "offline_wait_secs=0\n{}",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    assert_eq!(
        l.start(&["run", "offline", "--on", "helper", "touch $LAB/oops"])
            .code(),
        75
    );
    assert!(!l.dir.join("oops").exists());
}
#[test]
fn recover_results() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("block-fetch"), "").unwrap();
    let o = l
        .cmd(&["run", "lane", "mkdir -p out; echo recovered > out/data"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(252), "{o:?}");
    fs::remove_file(l.dir.join("block-fetch")).unwrap();
    l.ok(&["fetch", "lane"]);
    assert_eq!(
        fs::read_to_string(l.project.join("out/lane/data")).unwrap(),
        "recovered\n"
    );
}
#[test]
fn rejects_escape() {
    let l = Lab::new();
    symlink("../state", l.project.join("escape")).unwrap();
    assert!(
        !l.cmd(&["run", "lane", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !l.cmd(&["run", "../lane", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
}
#[test]
fn deadline_restarts_elsewhere() {
    let l = Lab::new();
    l.worker();
    let j=l.start(&["run","lane","if test \"$CFLEET_MACHINE\" = local; then mkdir -p out; echo done > out/file; else touch started; exec sleep 30; fi"]);
    l.until(|| {
        fs::read_dir(l.dir.join("remote/.cache/cfleet/mirrors"))
            .is_ok_and(|mut d| d.any(|e| e.unwrap().path().join("started").exists()))
    });
    l.ok(&["mine", "helper", "--in", "1s"]);
    assert_eq!(j.code(), 0);
    assert_eq!(
        fs::read_to_string(l.project.join("out/lane/file")).unwrap(),
        "done\n"
    );
    let jobs = l.json(&["ledger", "--jobs"]);
    assert_eq!(jobs["jobs"][0]["how"], "stopped");
    assert_eq!(jobs["jobs"][1]["attempt"], 2);
}
#[test]
fn committed_lane_overlay_and_deletions() {
    let l = Lab::new();
    l.git(&["init", "-q"]);
    for n in ["committed", "working", "deleted", "extra"] {
        fs::write(l.project.join(n), "old").unwrap();
    }
    fs::write(
        l.project.join("cfleet.toml"),
        "name='demo'\n[lanes]\ntest=['working','deleted']\n",
    )
    .unwrap();
    l.git(&["add", "."]);
    l.git(&["commit", "-qm", "fixture"]);
    fs::remove_file(l.project.join("deleted")).unwrap();
    for n in ["committed", "working", "extra"] {
        fs::write(l.project.join(n), "new").unwrap();
    }
    let snapshot = l.dir.join("snapshot");
    l.ok(&[
        "stage",
        "test",
        snapshot.to_str().unwrap(),
        "--also",
        "extra",
    ]);
    for n in ["working", "extra"] {
        assert_eq!(fs::read_to_string(snapshot.join(n)).unwrap(), "new")
    }
    assert_eq!(
        fs::read_to_string(snapshot.join("committed")).unwrap(),
        "old"
    );
    assert!(!snapshot.join("deleted").exists());
    for mode in ["all", "own"] {
        let dest = l.dir.join(mode);
        let mut args = vec![
            "stage",
            l.project.to_str().unwrap(),
            dest.to_str().unwrap(),
            mode,
        ];
        if mode == "own" {
            args.extend(["working", "deleted"])
        }
        l.ok(&args);
        assert_eq!(fs::read_to_string(dest.join("working")).unwrap(), "new");
        assert!(!dest.join("deleted").exists());
        assert_eq!(
            fs::read_to_string(dest.join("committed")).unwrap(),
            if mode == "all" { "new" } else { "old" }
        );
    }
}
#[test]
fn owner_priority_and_exclusive_admission() {
    let l = Lab::new();
    let first = l.start(&[
        "here",
        "--alone",
        "--",
        "sh",
        "-c",
        "touch active; until test -e release; do sleep .05; done",
    ]);
    l.until(|| l.project.join("active").exists());
    let normal = l.start(&["here", "--", "sh", "-c", "echo normal >> order"]);
    l.until(|| l.json(&["status"])["machines"][0]["waiting"] == 1);
    let urgent = l.start(&["here", "--owner", "--", "sh", "-c", "echo urgent >> order"]);
    l.until(|| l.json(&["status"])["machines"][0]["waiting"] == 2);
    assert!(!l.project.join("order").exists());
    fs::write(l.project.join("release"), "").unwrap();
    assert_eq!(first.code(), 0);
    assert_eq!(normal.code(), 0);
    assert_eq!(urgent.code(), 0);
    assert_eq!(
        fs::read_to_string(l.project.join("order")).unwrap(),
        "urgent\nnormal\n"
    );
}
#[test]
fn killed_waiter_does_not_block() {
    let l = Lab::new();
    l.ok(&["mine", "local"]);
    let mut waiting = l.start(&["here", "--", "true"]);
    l.until(|| l.json(&["status"])["machines"][0]["waiting"] == 1);
    waiting.0.kill().unwrap();
    waiting.0.wait().unwrap();
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(l.json(&["status"])["machines"][0]["waiting"], 0);
    assert_eq!(l.start(&["here", "--", "true"]).code(), 0);
}
#[test]
fn what_a_killed_caller_leaves_is_deleted() {
    let l = Lab::new();
    let state = l.dir.join("state");
    let old = |path: &Path, seconds: u64| {
        let at = std::time::SystemTime::now() - Duration::from_secs(seconds);
        fs::File::open(path).unwrap().set_modified(at).unwrap();
    };
    let copies = || -> Vec<PathBuf> {
        fs::read_dir(&state)
            .unwrap()
            .flatten()
            .filter(|e| e.path().join("snapshot").is_dir())
            .map(|e| e.path())
            .collect()
    };
    l.ok(&["mine", "local"]);
    let waiting = |lane: &str| {
        let before = copies();
        let job = l.start(&["run", lane, "true"]);
        let new = || copies().into_iter().find(|p| !before.contains(p));
        l.until(|| new().is_some());
        let new = new().unwrap();
        l.until(|| fs::read_to_string(state.join("state.json")).is_ok_and(|s| s.contains(lane)));
        (job, new)
    };
    let (mut killed, left) = waiting("killed");
    let (_alive, used) = waiting("alive");
    killed.0.kill().unwrap();
    killed.0.wait().unwrap();
    assert!(left.exists());
    // As versions without a lock named them, in use by one until lately.
    let (ancient, recent) = (state.join(".tmpAncien"), state.join(".tmpRecent"));
    for path in [&ancient, &recent] {
        fs::create_dir_all(path.join("snapshot")).unwrap();
    }
    for path in [&left, &used, &recent] {
        old(path, 3600);
    }
    old(&ancient, 3 * 86400);
    let _next = waiting("next");
    assert!(!left.exists() && !ancient.exists());
    assert!(used.exists() && recent.exists());
}
#[test]
fn preserve_local_output_until_recovered() {
    let l = Lab::new();
    let j=l.start(&["run","test","mkdir -p out; echo built > out/data; touch $LAB/started; until test -e $LAB/release; do sleep .05; done"]);
    l.until(|| l.dir.join("started").exists());
    let out = l.project.join("out/test/data");
    fs::create_dir_all(l.project.join("out/test")).unwrap();
    fs::write(&out, "mine").unwrap();
    fs::write(l.dir.join("release"), "").unwrap();
    assert_eq!(j.code(), 252);
    assert_eq!(fs::read_to_string(&out).unwrap(), "mine");
    fs::remove_file(&out).unwrap();
    l.ok(&["fetch", "test"]);
    assert_eq!(fs::read_to_string(out).unwrap(), "built\n");
}
#[test]
fn avoid_changes_queued_work_and_retains_pins() {
    let l = Lab::new();
    l.worker();
    l.ok(&["mine", "helper"]);
    l.ok(&["mine", "local"]);
    let j = l.start(&[
        "run",
        "test",
        "mkdir -p out; echo $CFLEET_MACHINE > out/where",
    ]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 1);
    l.ok(&["avoid", "helper"]);
    l.ok(&["mine", "local", "--off"]);
    l.ok(&["mine", "helper", "--off"]);
    assert_eq!(j.code(), 0);
    assert_eq!(
        fs::read_to_string(l.project.join("out/test/where")).unwrap(),
        "local\n"
    );
}
#[test]
fn no_command_or_env_in_ledger() {
    let l = Lab::new();
    l.ok(&[
        "run",
        "one",
        "--env",
        "NOTE=private-value",
        "echo private-argument",
    ]);
    let raw = fs::read_to_string(l.dir.join("state/jobs.jsonl")).unwrap();
    assert!(!raw.contains("private-"));
}
#[test]
fn previous_duration_enables_early_handoff() {
    let l = Lab::new();
    l.worker();
    let cmd = "if test $CFLEET_MACHINE = helper; then touch started; exec sleep 30; fi";
    // Seed a long successful sample without relying on wall-clock sleeps.
    l.ok(&["run", "test", "--on", "local", "--why", "fixture", "true"]);
    let path = l.dir.join("state/jobs.jsonl");
    let mut sample: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let j = l.start(&["run", "test", cmd]);
    l.until(|| l.json(&["status"])["jobs"][0]["machine"] == "helper");
    sample["fingerprint"] = l.json(&["status"])["jobs"][0]["fingerprint"].clone();
    sample["machine"] = "helper".into();
    sample["run_ms"] = 120000.into();
    l.ok(&["mine", "helper", "--now"]);
    assert_eq!(j.code(), 0);
    l.ok(&["mine", "helper", "--off"]);
    fs::write(&path, format!("{sample}\n")).unwrap();
    let second = l.start(&["run", "test", cmd]);
    l.until(|| {
        fs::read_dir(l.dir.join("remote/.cache/cfleet/mirrors"))
            .is_ok_and(|mut d| d.any(|e| e.unwrap().path().join("started").exists()))
    });
    let report = l.json(&["mine", "helper", "--in", "60s"]);
    assert_eq!(report["jobs"][0]["then"], "seek another slot now");
    assert_eq!(second.code(), 0);
    assert_eq!(l.json(&["ledger", "--jobs"])["jobs"][2]["machine"], "local");
}
#[test]
fn linux_requires_declared_portability_and_pins_respect_rules() {
    let l = Lab::new();
    l.worker_os("linux");
    fs::write(
        l.project.join("cfleet.toml"),
        "name='app'\n[needs]\nany='compile'\n",
    )
    .unwrap();
    let path = l.dir.join("state/machines.toml");
    let mut cfg = fs::read_to_string(&path).unwrap();
    cfg.push_str("may=['cpu']\nnever='restricted'\n");
    fs::write(path, cfg).unwrap();
    let placement = |cmd: &str| l.json(&["where", "run", "test", cmd])["machine"].clone();
    assert_eq!(placement("unknown"), "local");
    assert_eq!(placement("compile"), "helper");
    assert_eq!(placement("compile restricted"), "local");
    for flags in [["--env", "X=restricted"], ["--kind", "gpu"]] {
        assert!(
            !l.cmd(&[
                "where", "run", "test", "--on", "helper", "--why", "test", flags[0], flags[1],
                "compile"
            ])
            .output()
            .unwrap()
            .status
            .success()
        );
    }
    assert!(!l.dir.join("transport").exists());
}
#[test]
fn mac_placement_requires_mac_and_capabilities() {
    let l = Lab::new();
    let path = l.dir.join("state/machines.toml");
    let mut cfg = fs::read_to_string(&path).unwrap();
    cfg.push_str("\n[machine.mobile]\nos='macos'\nssh='fixture'\nthreads=4\nhas=['xcode']\nmay=['cpu','draw']\n");
    fs::write(path, cfg).unwrap();
    assert_eq!(
        l.json(&["where", "mac", "check", "--needs", "xcode", "test"])["machine"],
        "mobile"
    );
    assert!(
        !l.cmd(&[
            "where", "mac", "check", "--needs", "xcode", "--alone", "test"
        ])
        .output()
        .unwrap()
        .status
        .success()
    );
    assert!(!l.dir.join("transport").exists());
}

#[test]
fn killing_submitter_stops_local_process_group() {
    for here in [true, false] {
        let l = Lab::new();
        let cmd = "(sleep 1.4; touch $LAB/escaped) & touch $LAB/ready; wait";
        let mut j = if here {
            l.start(&["here", "--", "sh", "-c", cmd])
        } else {
            l.start(&["run", "kill", cmd])
        };
        l.until(|| l.dir.join("ready").exists());
        j.0.kill().unwrap();
        j.0.wait().unwrap();
        thread::sleep(Duration::from_millis(1650));
        assert!(!l.dir.join("escaped").exists());
        assert!(l.json(&["status"])["jobs"].as_array().unwrap().is_empty());
    }
}
#[test]
fn here_preserves_input_and_nested_allocation() {
    use std::io::Write;
    let l = Lab::new();
    let mut cmd = l.cmd(&[
        "here",
        "--",
        "sh",
        "-c",
        "cat; \"$TOOL\" here -- echo {threads}",
    ]);
    let mut job = cmd
        .env("TOOL", BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    job.stdin.take().unwrap().write_all(b"input\n").unwrap();
    assert_eq!(success(job.wait_with_output().unwrap()), "input\n4\n");
}
#[test]
fn unchanged_bytes_rewritten_in_different_lanes() {
    let l = Lab::new();
    for lane in ["first", "second", "first"] {
        l.ok(&["run", lane, "echo \"$FLEET_THREADS\" > out/a"]);
        let p = l.project.join("out").join(lane).join("a");
        assert_eq!(fs::read_to_string(&p).unwrap(), "4\n");
        fs::remove_file(p).unwrap();
    }
}
#[test]
fn quick_does_not_update_a_live_mirror() {
    let l = Lab::new();
    fs::write(l.project.join("value"), "original").unwrap();
    let job = l.start(&[
        "run",
        "same",
        "touch $LAB/ready; until test -f $LAB/done; do sleep .1; done",
    ]);
    l.until(|| l.dir.join("ready").exists());
    fs::write(l.project.join("value"), "changed").unwrap();
    assert_eq!(l.ok(&["run", "same", "--quick", "cat value"]), "original");
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(job.code(), 0);
}
#[test]
fn failed_command_keeps_code_if_fetch_fails() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("block-fetch"), "").unwrap();
    assert_eq!(
        l.start(&["run", "fail", "echo results > out/r; exit 7"])
            .code(),
        7
    );
    assert_eq!(l.start(&["fetch", "fail"]).code(), 252);
    fs::remove_file(l.dir.join("block-fetch")).unwrap();
    l.ok(&["fetch", "fail"]);
    assert_eq!(
        fs::read_to_string(l.project.join("out/fail/r")).unwrap(),
        "results\n"
    );
}
#[test]
fn queue_uses_existing_directory_and_respects_timeout() {
    let l = Lab::new();
    assert_eq!(
        l.ok(&[
            "queue",
            "local",
            "--dir",
            l.project.to_str().unwrap(),
            "--env",
            "TEST=ok",
            "--",
            "test -e cfleet.toml && echo $TEST"
        ]),
        "ok\n"
    );
    let j = l.start(&["queue", "local", "--limit", "1", "--", "sleep 20"]);
    assert_eq!(j.code(), 124);
    assert_eq!(l.json(&["ledger", "--ends"])["ends"]["timeout"], 1);
}
#[test]
fn seed_and_warm_cache() {
    let l = Lab::new();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='cache'\nseed='assets'\n",
    )
    .unwrap();
    l.ok(&[
        "run",
        "one",
        "mkdir -p assets target; echo first > assets/key; echo keep > target/data",
    ]);
    assert_eq!(l.ok(&["run", "two", "cat assets/key"]), "first\n");
    assert_eq!(
        l.ok(&["run", "one", "cat target/data; cat assets/key"]),
        "keep\nfirst\n"
    );
}
#[test]
fn paused_foreground_job_resumes() {
    let l = Lab::new();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='demo'\nplaying='test -e $LAB/game'\n",
    )
    .unwrap();
    let job = l.start(&[
        "run",
        "one",
        "touch $LAB/active; while ! test -f $LAB/done;do sleep .05; done",
    ]);
    l.until(|| l.dir.join("active").exists());
    fs::write(l.dir.join("game"), "").unwrap();
    thread::sleep(Duration::from_millis(1500));
    fs::write(l.dir.join("done"), "").unwrap();
    fs::remove_file(l.dir.join("game")).unwrap();
    assert_eq!(job.code(), 0);
    let ledger = l.json(&["ledger", "--jobs"]);
    assert!(ledger["jobs"][0]["paused_ms"].as_u64().unwrap() > 0);
    assert!(ledger["jobs"][0]["peak_mb"].as_u64().unwrap() > 0);
}
#[test]
fn unknown_options_do_not_leak_into_script() {
    let l = Lab::new();
    let output = l
        .cmd(&["run", "test", "echo \"$CFLEET_THREADS:$CFLEET_ON\""])
        .env("CFLEET_ON", "local")
        .env("CFLEET_WHY", "repeat")
        .env("CFLEET_WANT", "2")
        .output()
        .unwrap();
    assert_eq!(success(output), "2:\n");
}
#[test]
fn predictions_and_adaptive_admission() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(&cfg,format!("local='local'\n[machine.local]\nos='{}'\nthreads=4\nslots=1\nlimits={{cores=1024.0,max_jobs=2}}\n",std::env::consts::OS)).unwrap();
    let command = "touch $LAB/$CFLEET_THREADS-$MARK; while ! test -f $LAB/finish;do sleep .05;done";
    fs::write(l.dir.join("finish"), "").unwrap();
    l.ok(&["run", "sample", "--env", "MARK=seed", command]);
    let ledger = l.dir.join("state/jobs.jsonl");
    let mut r: Value = serde_json::from_str(&fs::read_to_string(&ledger).unwrap()).unwrap();
    r["run_ms"] = 10000.into();
    r["cpu_ms"] = 5000.into();
    fs::write(ledger, format!("{r}\n")).unwrap();
    fs::remove_file(l.dir.join("finish")).unwrap();
    let one = l.start(&["run", "one", "--env", "MARK=one", command]);
    l.until(|| l.dir.join("4-one").exists());
    let prediction = l.json(&["where", "run", "next", command]);
    assert_eq!(prediction["goes"], "local");
    assert_eq!(prediction["machines"][0]["usual"], 10);
    let two = l.start(&["run", "two", "--env", "MARK=two", command]);
    l.until(|| l.dir.join("4-two").exists());
    let third = l.start(&["run", "third", "--env", "MARK=three", command]);
    l.until(|| l.json(&["status"])["machines"][0]["queued"] == 1);
    assert!(!l.dir.join("4-three").exists());
    fs::write(l.dir.join("finish"), "").unwrap();
    assert_eq!([one.code(), two.code(), third.code()], [0, 0, 0]);
}
#[test]
fn simultaneous_callers_do_not_share_mirrors() {
    let l = Lab::new();
    l.worker();
    let first = l.start(&[
        "run",
        "same",
        "--on",
        "helper",
        "--why",
        "fixture",
        "touch $HOME/first; while ! test -f $HOME/release; do sleep .05; done",
    ]);
    l.until(|| l.dir.join("remote/first").exists());
    let second_state = l.dir.join("second");
    fs::create_dir(&second_state).unwrap();
    fs::copy(
        l.dir.join("state/machines.toml"),
        second_state.join("machines.toml"),
    )
    .unwrap();
    let second = Running(
        l.cmd(&[
            "run",
            "same",
            "--on",
            "helper",
            "--why",
            "fixture",
            "touch $HOME/second",
        ])
        .env("CFLEET_HOME", &second_state)
        .spawn()
        .unwrap(),
    );
    l.until(|| {
        fs::read_to_string(second_state.join("state.json"))
            .is_ok_and(|s| s.contains("\"retry_after\":{\"helper\""))
    });
    assert!(!second_state.join("jobs.jsonl").exists());
    assert!(!l.dir.join("remote/second").exists());
    fs::write(l.dir.join("remote/release"), "").unwrap();
    assert_eq!([first.code(), second.code()], [0, 0]);
    assert!(l.dir.join("remote/second").exists());
}
#[test]
fn queue_counts_waiters_once() {
    let l = Lab::new();
    l.worker();
    l.ok(&["mine", "local"]);
    l.ok(&["mine", "helper"]);
    let job = l.start(&["run", "test", "true"]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 1);
    let status = l.json(&["status"]);
    assert_eq!(
        status["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["queued"].as_u64().unwrap())
            .sum::<u64>(),
        1
    );
    assert!(status["jobs"][0]["wait_ms"].as_u64().unwrap() > 1000);
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(job.code(), 0);
}

#[test]
fn interrupted_transfers_are_reaped() {
    for kill in [true, false] {
        let l = Lab::new();
        let rsync = l.dir.join("bin/rsync");
        fs::write(
            &rsync,
            "#!/bin/sh\ntouch $LAB/sending\n(sleep 1; touch $LAB/escaped) & wait\n",
        )
        .unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o700)).unwrap();
        let mut j = l.start(&["run", "transfer", "touch $LAB/started"]);
        l.until(|| l.dir.join("sending").exists());
        if kill {
            j.0.kill().unwrap()
        } else {
            unsafe {
                libc::kill(j.0.id() as i32, libc::SIGTERM);
            }
        }
        j.0.wait().unwrap();
        thread::sleep(Duration::from_millis(1250));
        assert!(!l.dir.join("escaped").exists());
        assert!(!l.dir.join("started").exists());
        fs::remove_file(rsync).unwrap();
        l.ok(&["run", "transfer", "true"]);
    }
}
#[test]
fn warm_inputs_reuse_bytes_across_checkouts() {
    let l = Lab::new();
    let data = vec![b'j'; 1024 * 1024];
    fs::write(l.project.join("data"), &data).unwrap();
    let cmd = "stat -c %y data 2>/dev/null || stat -f %Fm data";
    let first = l.ok(&["run", "lane", cmd]);
    let second = l.dir.join("other");
    fs::create_dir(&second).unwrap();
    fs::write(second.join("data"), &data).unwrap();
    fs::copy(l.project.join("cfleet.toml"), second.join("cfleet.toml")).unwrap();
    let second_output = success(
        l.cmd(&["run", "lane", cmd])
            .current_dir(&second)
            .output()
            .unwrap(),
    );
    assert_eq!(first, second_output);
    fs::write(l.project.join("data"), vec![b'k'; data.len()]).unwrap();
    assert_ne!(first, l.ok(&["run", "lane", cmd]));
    let rows = l.json(&["ledger", "--jobs", "--files"]);
    assert_eq!(rows["jobs"][1]["sent_bytes"], 0);
    assert!(rows["jobs"][0]["sent_bytes"].as_u64().unwrap() >= data.len() as u64);
    assert_eq!(rows["jobs"][0]["files"], rows["jobs"][1]["files"]);
    assert_ne!(rows["jobs"][2]["files"], rows["jobs"][1]["files"]);
}

#[test]
fn exit_255_with_failed_fetch_is_never_replayed() {
    let l = Lab::new();
    l.worker();
    let p = l.dir.join("state/machines.toml");
    fs::write(
        &p,
        format!("{}\nleaves=true\n", fs::read_to_string(&p).unwrap()),
    )
    .unwrap();
    fs::write(l.dir.join("block-fetch"), "").unwrap();
    let j = l.start(&[
        "run",
        "once",
        "echo ran >> $HOME/count; echo done > out/r; exit 255",
    ]);
    assert_eq!(j.code(), 255);
    assert_eq!(
        fs::read_to_string(l.dir.join("remote/count")).unwrap(),
        "ran\n"
    );
    assert_eq!(l.json(&["ledger", "--ends"])["ends"]["not fetched"], 1);
    fs::remove_file(l.dir.join("block-fetch")).unwrap();
    l.ok(&["fetch", "once"]);
    assert_eq!(
        fs::read_to_string(l.project.join("out/once/r")).unwrap(),
        "done\n"
    );
}

#[test]
fn private_install_and_rollback() {
    let l = Lab::new();
    let root = l.dir.join("prefix");
    let base = root.to_str().unwrap();
    l.ok(&["install", "--prefix", base]);
    let launcher = root.join("bin/cfleet");
    let build = fs::read_link(&launcher).unwrap();
    // Represent an older managed build without modifying a signed executable.
    use sha2::{Digest, Sha256};
    let fixture = b"#!/bin/sh\necho previous\n";
    let digest: String = Sha256::digest(fixture)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let second = build.parent().unwrap().join(&digest);
    fs::write(&second, fixture).unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
    l.ok(&["install", "--prefix", base, "--use", &digest]);
    assert_eq!(fs::read_link(&launcher).unwrap(), second);
    assert_eq!(
        success(Command::new(&launcher).output().unwrap()),
        "previous\n"
    );
    l.ok(&["install", "--prefix", base, "--back"]);
    assert_eq!(fs::read_link(&launcher).unwrap(), build);
    l.ok(&["install", "--prefix", base, "--uninstall"]);
    assert!(!launcher.exists());
    assert!(build.exists());
    fs::write(&launcher, "mine").unwrap();
    assert!(
        !l.cmd(&["install", "--prefix", base])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(launcher).unwrap(), "mine");
    assert!(!l.dir.join("user/.local").exists());
}

#[test]
fn live_probe_only_on_request() {
    let l = Lab::new();
    l.worker();
    l.ok(&["status"]);
    assert!(!l.dir.join("transport").exists());
    let v = l.json(&["status", "--probe"]);
    for m in v["machines"].as_array().unwrap() {
        assert_eq!(m["on"], true);
        assert!(m["cores"].as_u64().unwrap() >= 1);
        assert!(m["memory"].as_u64().unwrap() > 0);
        assert!(m["cores_used"].as_f64().unwrap() >= 0.);
    }
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(
        l.json(&["status", "helper", "--probe"])["machines"][0]["on"],
        false
    );
}
#[test]
fn activity_heartbeat_blocks_then_releases() {
    let l = Lab::new();
    let p = l.dir.join("state/machines.toml");
    let file = l.dir.join("activity");
    fs::write(
        &p,
        format!(
            "{}\nlimits={{activity_file={:?}}}\n",
            fs::read_to_string(&p).unwrap(),
            file
        ),
    )
    .unwrap();
    let job = l.start(&["run", "test", "touch $LAB/ran"]);
    l.until(|| {
        fs::read_to_string(l.dir.join("state/state.json"))
            .is_ok_and(|s| s.contains("\"retry_after\":{\"local\""))
    });
    assert!(!l.dir.join("state/jobs.jsonl").exists());
    assert!(!l.dir.join("ran").exists());
    fs::write(file, "idle\n").unwrap();
    assert_eq!(job.code(), 0);
}
#[test]
fn output_of_a_job_that_was_held_first_is_kept() {
    let l = Lab::new();
    keeping(&l, 1);
    let p = l.dir.join("state/machines.toml");
    let file = l.dir.join("activity");
    let old = fs::read_to_string(&p).unwrap();
    fs::write(&p, format!("{old}\nlimits={{activity_file={file:?}}}\n")).unwrap();
    let job = l.start(&["run", "test", "echo what went wrong; exit 9"]);
    l.until(|| {
        fs::read_to_string(l.dir.join("state/state.json"))
            .is_ok_and(|s| s.contains("\"retry_after\":{\"local\""))
    });
    fs::write(file, "idle\n").unwrap();
    assert_eq!(job.code(), 9);
    let failed = l.json(&["failed"]);
    assert_eq!(failed["failed"][0]["output"], "what went wrong\n");
}
#[test]
fn a_damaged_ledger_costs_only_the_damaged_line() {
    use std::io::Write;
    let l = Lab::new();
    let ledger = l.dir.join("state/jobs.jsonl");
    l.ok(&["run", "a", "true"]);
    // What a power cut leaves: part of a line, cut within a character, or nothing but zeros.
    for (n, damage) in [b"{\"id\":\"\xc3".as_slice(), b"{\"id\":\"x", &[0; 50]]
        .into_iter()
        .enumerate()
    {
        let mut f = fs::File::options().append(true).open(&ledger).unwrap();
        f.write_all(damage).unwrap();
        l.ok(&["here", "--", "true"]);
        l.ok(&["run", "a", "true"]);
        l.ok(&["mine", "local", "--now"]);
        l.ok(&["mine", "local", "--off"]);
        let all = l.json(&["ledger"]);
        assert_eq!(all["attempts"], 3 + 2 * n, "{damage:?}");
    }
}
#[test]
fn owner_activity_stops_all_of_a_job_and_moves_it() {
    let l = Lab::new();
    l.worker();
    let file = l.dir.join("activity");
    let p = l.dir.join("state/machines.toml");
    let cfg = fs::read_to_string(&p).unwrap();
    fs::write(
        &p,
        format!("{cfg}\n[machine.helper.limits]\nactivity_file={file:?}\n"),
    )
    .unwrap();
    fs::write(&file, "idle\n").unwrap();
    // A session of its own is out of reach for a signal to the group, and it
    // keeps the job's output open.
    let job = l.start(&[
        "run",
        "task",
        "test $CFLEET_MACHINE = helper || exit 0
perl -MPOSIX -e 'POSIX::setsid(); open F, \">$ENV{LAB}/pid\"; print F $$; close F; sleep 60' &
until test -s $LAB/pid; do sleep .05; done; touch $LAB/running; wait",
    ]);
    l.until(|| l.dir.join("running").exists());
    let pid: i32 = fs::read_to_string(l.dir.join("pid"))
        .unwrap()
        .parse()
        .unwrap();
    fs::write(&file, "game\n").unwrap();
    assert_eq!(job.code(), 0);
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!alive.success(), "{pid} outlived its job");
    let ends = l.json(&["ledger", "--ends"]);
    assert_eq!(ends["ends"]["stopped"], 1);
    assert_eq!(ends["ends"]["passed"], 1);
}
#[test]
fn reports_and_short_forms() {
    let l = Lab::new();
    assert!(
        l.ok(&["where", "test", "true"])
            .contains("Would start on local")
    );
    assert!(l.ok(&["here", "status"]).contains("Nothing running"));
    for _ in 0..2 {
        l.ok(&["run", "test", "echo ok"]);
    }
    let data = l.json(&["ledger", "local", "--repeats", "--files"]);
    assert_eq!(data["again"]["after_success"]["jobs"], 1);
    assert_eq!(data["by_project"][0]["jobs"], 2);
    let o = l
        .cmd(&["run", "test", "true"])
        .env("CFLEET_QUICK", "1")
        .output()
        .unwrap();
    success(o);
}

#[test]
fn offline_destination_cannot_interrupt_a_live_job() {
    let l = Lab::new();
    l.worker();
    let cmd = "touch $LAB/running; while ! test -f $LAB/done; do sleep .05; done";
    l.ok(&["free", "local"]);
    fs::write(l.dir.join("done"), "").unwrap();
    l.ok(&["run", "task", cmd]);
    fs::remove_file(l.dir.join("done")).unwrap();
    fs::remove_file(l.dir.join("running")).unwrap();
    let file = l.dir.join("state/jobs.jsonl");
    let mut row: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    row["run_ms"] = 120000.into();
    fs::write(&file, format!("{row}\n")).unwrap();
    fs::write(l.dir.join("offline"), "").unwrap();
    let job = l.start(&["run", "task", cmd]);
    l.until(|| l.dir.join("running").exists());
    l.ok(&["mine", "local", "--in", "60s"]);
    l.until(|| l.json(&["status"])["jobs"][0]["retry_after"]["helper"].is_number());
    l.ok(&["mine", "local", "--off"]);
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(job.code(), 0);
    assert_eq!(l.json(&["ledger", "--jobs"])["attempts"], 2);
}
#[test]
fn early_handoff_requires_worker_acknowledgement() {
    let l = Lab::new();
    l.worker();
    l.ok(&["free", "local"]);
    let cmd = "if test $CFLEET_MACHINE = local; then touch $LAB/running; while ! test -f $LAB/done;do sleep .05;done;else echo moved > out/result;fi";
    fs::write(l.dir.join("done"), "").unwrap();
    l.ok(&["run", "task", cmd]);
    fs::remove_file(l.dir.join("done")).unwrap();
    fs::remove_file(l.dir.join("running")).unwrap();
    let file = l.dir.join("state/jobs.jsonl");
    let mut row: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    row["run_ms"] = 120000.into();
    fs::write(&file, format!("{row}\n")).unwrap();
    let job = l.start(&["run", "task", cmd]);
    l.until(|| l.dir.join("running").exists());
    l.ok(&["mine", "local", "--in", "60s"]);
    assert_eq!(job.code(), 0);
    assert!(
        fs::read_to_string(l.dir.join("transport"))
            .unwrap()
            .contains("__reserve")
    );
    assert_eq!(
        fs::read_to_string(l.project.join("out/task/result")).unwrap(),
        "moved\n"
    );
}

#[test]
fn lost_worker_expires_before_replaying_original_inputs() {
    let l = Lab::new();
    l.worker();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(&cfg, fs::read_to_string(&cfg).unwrap() + "leaves=true\n").unwrap();
    fs::write(l.dir.join("drop"), "").unwrap();
    fs::write(l.project.join("input"), "original").unwrap();
    let mut job = l.start(&[
        "run",
        "failover",
        r#"
        if [ "$CFLEET_MACHINE" = helper ]; then
            trap 'touch "$LAB/stopped"; exit 0' TERM
            (sleep 2; touch "$LAB/escaped") &
            touch "$LAB/running"
            wait
        else
            test -f "$LAB/stopped" && cp input out/answer
        fi"#,
    ]);
    l.until(|| l.dir.join("running").exists());
    fs::write(l.project.join("input"), "changed").unwrap();
    l.until(|| l.dir.join("stopped").exists());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = job.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "worker did not fail over"
        );
        thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success());
    assert!(start.elapsed() >= Duration::from_secs(20));
    assert!(!l.dir.join("escaped").exists());
    assert_eq!(
        fs::read_to_string(l.project.join("out/failover/answer")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_dir(l.dir.join("state/pending")).unwrap().count(),
        0
    );
    assert_eq!(
        fs::read_dir(l.dir.join("state/unconfirmed"))
            .unwrap()
            .count(),
        1
    );
}
#[test]
fn termination_preserves_signal_code_and_frees_slot() {
    let l = Lab::new();
    let job = l.start(&["here", "--", "sh", "-c", "touch $LAB/running; sleep 20"]);
    l.until(|| l.dir.join("running").exists());
    unsafe {
        libc::kill(job.0.id() as i32, libc::SIGTERM);
    }
    assert_eq!(job.code(), 143);
    assert_eq!(l.json(&["status"])["jobs"], serde_json::json!([]));
}
#[test]
fn gpu_exclusivity_leaves_room_for_cpu_work() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(&cfg, fs::read_to_string(&cfg).unwrap() + "gpu_slots=2\n").unwrap();
    let gpu = l.start(&[
        "run",
        "render",
        "-t",
        "1",
        "--kind",
        "gpu",
        "touch $LAB/running; while test ! -f $LAB/release; do sleep .05; done",
    ]);
    l.until(|| l.dir.join("running").exists());
    let exclusive = l.start(&[
        "queue",
        "local",
        "-t",
        "1",
        "--gpu-alone",
        "--",
        "touch $LAB/exclusive",
    ]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 2);
    let cpu = l.start(&["run", "cpu", "-t", "1", "--no-gpu", "true"]);
    assert_eq!(cpu.code(), 0);
    assert!(!l.dir.join("exclusive").exists());
    fs::write(l.dir.join("release"), "").unwrap();
    assert_eq!(gpu.code(), 0);
    assert_eq!(exclusive.code(), 0);
    assert!(l.dir.join("exclusive").exists());
}
#[test]
fn nested_run_reuses_parent_and_rejects_recursive_lane() {
    let l = Lab::new();
    l.worker();
    let mut cmd = l.cmd(&["here","--alone","-t","2","--",BIN,"run","nested",
      r#"echo "$CFLEET_MACHINE $CFLEET_THREADS" > out/info; if "$TOOL" run nested true 2>out/error; then exit 1; fi"#]);
    assert_eq!(Running(cmd.env("TOOL", BIN).spawn().unwrap()).code(), 0);
    assert_eq!(
        fs::read_to_string(l.project.join("out/nested/info")).unwrap(),
        "local 2\n"
    );
    assert!(
        fs::read_to_string(l.project.join("out/nested/error"))
            .unwrap()
            .contains("active lane")
    );
    assert!(!l.dir.join("transport").exists());
    assert_eq!(l.json(&["status"])["jobs"], serde_json::json!([]));
}

#[test]
fn custom_renderers_and_legacy_slots() {
    let l = Lab::new();
    let prefix = l.dir.join("compat");
    fs::write(
        l.project.join("cfleet.toml"),
        format!(
            "name='work'\ntools='render-tool'\nold_locks='{}'\n",
            prefix.display()
        ),
    )
    .unwrap();
    assert_eq!(
        l.json(&["where", "run", "check", "render-tool"])["needs"],
        "draw"
    );
    let other = fs::File::create(l.dir.join("compat-2.lock")).unwrap();
    other.lock().unwrap();
    let job = l.start(&["run", "check", "--alone", "touch $LAB/began"]);
    l.until(|| l.dir.join("compat-quiet.lock").exists());
    assert!(!l.dir.join("began").exists());
    drop(other);
    assert_eq!(job.code(), 0);
    assert!(l.dir.join("began").exists());
}

#[test]
fn concurrent_submissions_drain_and_account_for_every_job() {
    let l = Lab::new();
    for batch in 0..3 {
        let jobs: Vec<_> = (0..8)
            .map(|i| {
                l.start(&[
                    "here",
                    "-t",
                    "2",
                    "--",
                    "sh",
                    "-c",
                    &format!("echo {batch}-{i} >> $LAB/results; sleep .08"),
                ])
            })
            .collect();
        for job in jobs {
            let status = l.json(&["status"]);
            assert!(status["machines"][0]["running"].as_u64().unwrap() <= 2);
            assert!(status["machines"][0]["threads"].as_u64().unwrap() <= 4);
            assert_eq!(job.code(), 0);
        }
    }
    assert_eq!(
        fs::read_to_string(l.dir.join("results"))
            .unwrap()
            .lines()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        24
    );
    assert_eq!(
        l.json(&["ledger", "--jobs"])["jobs"]
            .as_array()
            .unwrap()
            .len(),
        24
    );
    assert_eq!(l.json(&["status"])["jobs"], serde_json::json!([]));
    assert_eq!(fs::read_dir(l.dir.join("state/active")).unwrap().count(), 0);
}

// Advertise each target through the fixture transport. The worker artifact
// is deliberately a host executable. This tests dispatch and the wire
// protocol without pretending to execute foreign machine code.
#[test]
fn worker_target_matrix_runs_entirely_on_the_host() {
    for (os, arch, uname) in [
        ("macos", "aarch64", "Darwin arm64"),
        ("linux", "aarch64", "Linux aarch64"),
        ("linux", "x86_64", "Linux x86_64"),
    ] {
        let l = Lab::new();
        l.worker_os(os);
        fs::write(l.dir.join("platform"), uname).unwrap();
        let package = l.dir.join(format!("state/workers/{os}-{arch}"));
        fs::create_dir_all(&package).unwrap();
        fs::copy(BIN, package.join("cfleet")).unwrap();
        let verb = if os == "macos" { "mac" } else { "run" };
        fs::write(l.project.join("input"), uname).unwrap();
        l.ok(&[
            verb,
            "matrix",
            "--needs",
            "render",
            "test \"$CFLEET_MACHINE\" = helper && cp input out/proof",
        ]);
        assert_eq!(
            fs::read_to_string(l.project.join("out/matrix/proof")).unwrap(),
            uname
        );
        assert_eq!(
            l.json(&["ledger", "--jobs"])["jobs"][0]["machine"],
            "helper"
        );
        assert!(
            fs::read_to_string(l.dir.join("transport"))
                .unwrap()
                .contains("__worker")
        );
    }
}

#[test]
fn mismatched_worker_and_missing_cross_build_fail_before_execution() {
    let l = Lab::new();
    l.worker_os("macos");
    fs::write(l.dir.join("platform"), "Linux aarch64").unwrap();
    let probe = || l.json(&["status", "helper", "--probe"])["machines"][0]["on"].clone();
    assert_eq!(probe(), false);
    let arch = if std::env::consts::ARCH == "aarch64" {
        "x86_64"
    } else {
        "arm64"
    };
    fs::write(l.dir.join("platform"), format!("Darwin {arch}")).unwrap();
    assert_eq!(probe(), false);
    for unsupported in ["Unknown cpu", "Darwin x86_64"] {
        fs::write(l.dir.join("platform"), unsupported).unwrap();
        assert_eq!(probe(), false);
    }
    assert!(!l.dir.join("remote/.cache/cfleet/bin").exists());
}

// Replay ordered cases with known results. Each case starts with
// clean returned files but retains the warm mirrors and the job history.
#[test]
fn saved_cases() {
    use serde_json::json;
    let l = Lab::new();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='demo'\n[lanes]\nhead=[]\nown='a'\n",
    )
    .unwrap();
    for file in ["a", "b"] {
        fs::write(l.project.join(file), "old\n").unwrap();
    }
    l.git(&["init", "-q"]);
    l.git(&["add", "."]);
    l.git(&["commit", "-qm", "fixture"]);
    for file in ["a", "b"] {
        fs::write(l.project.join(file), "edited\n").unwrap();
    }
    let cases: Vec<Value> = serde_json::from_str(include_str!("cases.json")).unwrap();
    for case in cases {
        let out = l.project.join("out");
        if out.exists() {
            fs::remove_dir_all(&out).unwrap();
        }
        let mut args: Vec<String> = serde_json::from_value(case["args"].clone()).unwrap();
        // The cases were recorded with Bash. These two cases ask for the
        // native OS capability and verify the native shell respectively.
        if std::env::consts::OS == "macos" {
            for arg in &mut args {
                if arg == "linux" {
                    *arg = "macos".into()
                }
                *arg = arg.replace("$BASH_VERSION", "$ZSH_VERSION");
            }
        }
        let words: Vec<_> = args.iter().map(String::as_str).collect();
        let output = l.cmd(&words).output().unwrap();
        assert_eq!(
            output.status.code(),
            case["code"].as_i64().map(|n| n as i32),
            "{words:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = if words.contains(&"--json") {
            let v: Value = serde_json::from_slice(&output.stdout).unwrap();
            let machines = || v["machines"].as_array().unwrap().iter();
            match words[0] {
                "where" => json!([
                    !v["goes"].is_null(),
                    v["needs"],
                    machines()
                        .map(|m| json!([m["can"], m["free"]]))
                        .collect::<Vec<_>>()
                ]),
                "status" => json!(
                    machines()
                        .map(|m| json!([m["running"], m["queued"]]))
                        .collect::<Vec<_>>()
                ),
                "mine" => v["mine"].clone(),
                "ledger" => {
                    let mut codes = v["jobs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|j| !j["started"].is_null())
                        .map(|j| j["code"].as_i64().unwrap())
                        .collect::<Vec<_>>();
                    codes.sort_unstable();
                    json!(codes)
                }
                _ => v,
            }
        } else {
            json!(String::from_utf8(output.stdout).unwrap())
        };
        let mut expected = case["stdout"].clone();
        // Needing macOS means a Mac job, which may draw unless it says otherwise.
        if words.contains(&"macos") && words[0] == "where" {
            expected[1] = json!("draw");
        }
        assert_eq!(actual, expected, "{words:?}");
        let mut files = json!({});
        if words[0] == "stage" {
            for key in ["a", "b"] {
                files[key] = json!(fs::read_to_string(l.project.join(words[2]).join(key)).unwrap());
            }
        } else if out.exists() {
            for e in walkdir::WalkDir::new(&out) {
                let e = e.unwrap();
                if e.file_type().is_file() {
                    files[e.path().strip_prefix(&l.project).unwrap().to_str().unwrap()] =
                        json!(fs::read_to_string(e.path()).unwrap());
                }
            }
        }
        assert_eq!(files, case["outputs"], "{words:?}");
    }
}

#[test]
fn allowed_job_can_pass_waiters_until_next_reservation() {
    let l = Lab::new();
    l.ok(&["mine", "local", "--now"]);
    let waiting = l.start(&["here", "--", "touch", "ordinary"]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 1);
    let job = l.start(&[
        "here",
        "--allowed",
        "approved this build",
        "--",
        "sh",
        "-c",
        "touch started; sleep 40",
    ]);
    l.until(|| l.project.join("started").exists());
    assert!(l.ok(&["status"]).contains("approved this build"));
    assert!(!l.project.join("ordinary").exists());
    l.ok(&["mine", "local", "--now"]);
    assert_eq!(job.code(), 250);
    assert!(
        l.json(&["ledger", "--reasons"])["reasons"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("approved this build"))
    );
    assert!(!l.project.join("ordinary").exists());
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(waiting.code(), 0);
}

#[test]
fn single_use_permission_respects_eligibility_and_expires_on_drain() {
    let l = Lab::new();
    l.worker();
    l.ok(&["mine", "local"]);
    l.ok(&["mine", "helper", "--now"]);
    for why in [" ", "permitted"] {
        let p = l
            .cmd(&["run", "work", "--allowed", why, "true"])
            .output()
            .unwrap();
        assert!(!p.status.success());
        if why == "permitted" {
            assert!(String::from_utf8_lossy(&p.stderr).contains("--on"))
        }
    }
    l.ok(&["mine", "local", "--off"]);
    l.ok(&["avoid", "helper"]);
    assert_eq!(
        l.json(&["where", "run", "work", "--allowed", "permitted", "true"])["machine"],
        "helper"
    );
    assert_eq!(
        l.json(&["where", "run", "work", "true"])["machine"],
        "local"
    );
    let job=l.start(&["run","work","--allowed","permitted",
        "if test $CFLEET_MACHINE = helper; then touch $LAB/started; sleep 40; else touch out/retried; fi"]);
    l.until(|| l.dir.join("started").exists());
    l.ok(&["mine", "helper", "--in", "1s"]);
    assert_eq!(job.code(), 0);
    assert!(l.project.join("out/work/retried").exists());
    assert_eq!(
        l.json(&["ledger", "--jobs"])["jobs"][1]["allowed"],
        Value::Null
    );
    assert_eq!(
        l.ok(&[
            "run",
            "again",
            "--allowed",
            "approved again",
            "echo $CFLEET_MACHINE"
        ])
        .trim(),
        "helper"
    );
}

#[test]
fn shared_assets_require_both_opt_ins_and_filter_private_files() {
    let l = Lab::new();
    l.worker();
    let cfg = l.dir.join("state/machines.toml");
    let original = fs::read_to_string(&cfg).unwrap();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nshared=['assets','private']\n",
    )
    .unwrap();
    fs::write(&cfg, format!("{original}\nshared=['assets']\n")).unwrap();
    for folder in ["assets", "private"] {
        let dir = l.dir.join("remote").join(folder);
        fs::create_dir(&dir).unwrap();
        for file in [
            "data",
            "test.P12",
            "id_rsa",
            ".env.production",
            "Credentials",
        ] {
            fs::write(dir.join(file), "fixture").unwrap();
        }
    }
    l.ok(&["run", "create", "--kind", "gpu", "true"]);
    let files = walkdir::WalkDir::new(l.dir.join("state/shared"))
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.file_name().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0], "data");
    fs::remove_dir_all(l.dir.join("remote/assets")).unwrap();
    fs::write(
        &cfg,
        format!("{original}\nshared=['assets']\nleaves=true\n"),
    )
    .unwrap();
    l.ok(&[
        "run",
        "use",
        "--kind",
        "gpu",
        "test -f \"$HOME/assets/data\"",
    ]);
}

#[test]
fn prune_respects_active_and_unmanaged_directories() {
    let l = Lab::new();
    let state = l.dir.join("state");
    for dir in ["mirrors", "locks", "usage"] {
        fs::create_dir_all(state.join(dir)).unwrap();
    }
    let held = "a".repeat(41);
    let cold = "b".repeat(41);
    let external = "c".repeat(41);
    for name in [&held, &cold, &external] {
        let dir = state.join("mirrors").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("keep"), "fixture").unwrap();
        if name != &external {
            fs::write(state.join("usage").join(name), []).unwrap();
        }
    }
    let lock = fs::File::create(state.join("locks").join(&held)).unwrap();
    lock.lock().unwrap();
    let cfg = state.join("machines.toml");
    fs::write(
        &cfg,
        fs::read_to_string(&cfg).unwrap() + "limits={min_disk_gb=4000000000}\n",
    )
    .unwrap();
    let job = l.start(&["run", "trigger", "true"]);
    l.until(|| !state.join("mirrors").join(&cold).exists());
    assert!(state.join("mirrors").join(&held).join("keep").exists());
    assert!(state.join("mirrors").join(&external).join("keep").exists());
    unsafe {
        libc::kill(job.0.id() as i32, libc::SIGTERM);
    }
    assert_eq!(job.code(), 143);
}

#[test]
fn a_job_goes_on_when_nobody_reads_the_output_any_more() {
    // As with `cfleet run ... 2>&1 | head -1`: what cfleet says itself has nowhere
    // to go, which is no reason to lose the job or its results.
    let l = Lab::new();
    l.worker();
    for on in ["local", "helper"] {
        let mut job = l.start(&[
            "run",
            on,
            "--on",
            on,
            "mkdir -p out; echo kept > out/result",
        ]);
        drop(job.0.stdout.take());
        drop(job.0.stderr.take());
        assert_eq!(job.code(), 0, "{on}");
        let result = l.project.join("out").join(on).join("result");
        assert_eq!(fs::read_to_string(result).unwrap(), "kept\n");
    }
    for look in [["status"].as_slice(), &["api", "machines"]] {
        let mut look = l.start(look);
        drop(look.0.stdout.take());
        assert_eq!(look.code(), 0);
    }
    assert!(!l.dir.join("state/errors.jsonl").exists());
}

#[test]
fn a_sparse_file_counts_as_what_it_takes_on_the_disk() {
    let l = Lab::new();
    let state = l.dir.join("state");
    let name = "d".repeat(41);
    let dir = state.join("mirrors").join(&name);
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(state.join("usage")).unwrap();
    fs::write(state.join("usage").join(&name), []).unwrap();
    // As the index of Xcode's compile cache: 40 GB long, and next to nothing on the disk.
    let index = fs::File::create(dir.join("index")).unwrap();
    index.set_len(40 << 30).unwrap();
    let cfg = state.join("machines.toml");
    let old = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, old + "limits={max_cache_gb=1}\n").unwrap();
    l.ok(&["run", "other", "true"]);
    assert!(dir.join("index").exists());
}

#[test]
fn worker_reports_forward_and_fall_back_without_mutating_local_holds() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(
        &cfg,
        format!(
            "coordinator='fixture'\n{}",
            fs::read_to_string(&cfg).unwrap()
        ),
    )
    .unwrap();
    let bin = l.dir.join("remote/.local/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        bin.join("cfleet"),
        "#!/bin/sh\ntest \"$CFLEET_FORWARDED\" = 1 || exit 42\nprintf '%s\\n' \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(bin.join("cfleet"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(l.ok(&["mine", "local", "--now"]), "mine\nlocal\n--now\n");
    assert_eq!(l.ok(&["status", "--threads"]), "status\n--threads\n");
    assert_eq!(l.ok(&["ledger", "2", "--jobs"]), "ledger\n2\n--jobs\n");
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(l.start(&["mine", "local", "--now"]).code(), 75);
    assert_eq!(l.start(&["free", "local"]).code(), 75);
    assert!(l.json(&["status"])["machines"][0]["mine"].is_null());
    assert_eq!(l.json(&["ledger"])["attempts"], 0);
    assert_eq!(l.start(&["here", "--", "touch", "forbidden"]).code(), 75);
    assert!(!l.project.join("forbidden").exists());
}

#[test]
fn worker_here_uses_coordinator_permissions_limits_and_ledger() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(
        &cfg,
        format!(
            "coordinator='fixture'\n{}",
            fs::read_to_string(&cfg).unwrap()
        ),
    )
    .unwrap();
    let bin = l.dir.join("remote/.local/bin");
    fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("cfleet");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport CFLEET_HOME=\"$LAB/central\"\nexec '{}' \"$@\"\n",
            BIN
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let central = l.dir.join("central");
    fs::create_dir(&central).unwrap();
    fs::write(central.join("machines.toml"),format!("local='central'\n[machine.central]\nos='{}'\nthreads=4\n[machine.local]\nos='{}'\nssh='client'\nthreads=2\n",std::env::consts::OS,std::env::consts::OS)).unwrap();
    l.ok(&["mine", "local", "--now"]);
    let waiting = l.start(&["here", "--alone", "--", "touch", "ordinary"]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 1);
    assert!(!l.project.join("ordinary").exists());
    let allowed = l.start(&[
        "here",
        "--allowed",
        "one build",
        "--",
        "sh",
        "-c",
        "echo {threads} > grant; sleep 25",
    ]);
    l.until(|| l.project.join("grant").exists());
    assert_eq!(fs::read_to_string(l.project.join("grant")).unwrap(), "2\n");
    assert!(l.dir.join("user/.cache/cfleet/admission").exists());
    assert!(!l.project.join("ordinary").exists());
    l.ok(&["mine", "local", "--now"]);
    assert_eq!(allowed.code(), 250);
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(waiting.code(), 0);
    assert_eq!(l.json(&["ledger", "--jobs"])["attempts"], 2);
    assert_eq!(l.json(&["here", "ledger"])["attempts"], 2);
    assert_eq!(l.json(&["status"])["jobs"], serde_json::json!([]));
}

#[test]
fn linux_quota_is_applied_to_the_allocated_width() {
    let l = Lab::new();
    l.worker_os("linux");
    fs::write(l.dir.join("platform"), "Linux x86_64").unwrap();
    let dir = l.dir.join("state/workers/linux-x86_64");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(BIN, dir.join("cfleet")).unwrap();
    let p = l.dir.join("state/machines.toml");
    fs::write(
        &p,
        fs::read_to_string(&p).unwrap() + "limits={systemd_scope=true}\n",
    )
    .unwrap();
    let shim = l.dir.join("bin/systemd-run");
    fs::write(
        &shim,
        r#"#!/bin/sh
set -eu
test "$1" != "--help" || { echo "  --expand-environment=BOOL"; exit; }
test "$1" = "--user"
test "$2" = "--scope"
while test "$1" != "--"; do echo "$1" >> "$LAB/scope"; shift; done
shift
exec "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(l.ok(&["run", "check", "-t", "9", "echo {threads}"]), "3\n");
    assert!(
        fs::read_to_string(l.dir.join("scope"))
            .unwrap()
            .contains("CPUQuota=300%")
    );
    assert!(
        fs::read_to_string(l.dir.join("scope"))
            .unwrap()
            .contains("--expand-environment=no")
    );
    assert!(
        !fs::read_to_string(l.dir.join("scope"))
            .unwrap()
            .contains("Memory")
    );
}

#[test]
fn a_job_over_its_memory_limit_says_so() {
    let l = Lab::new();
    l.worker_os("linux");
    fs::write(l.dir.join("platform"), "Linux x86_64").unwrap();
    let dir = l.dir.join("state/workers/linux-x86_64");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(BIN, dir.join("cfleet")).unwrap();
    let p = l.dir.join("state/machines.toml");
    let pool = fs::read_to_string(&p).unwrap();
    for bad in [
        "job_memory_gb=8",
        "systemd_scope=true,job_memory_gb=0",
        "systemd_scope=true,job_memory_gb=-1",
    ] {
        fs::write(&p, format!("{pool}limits={{{bad}}}\n")).unwrap();
        let o = l.cmd(&["status"]).output().unwrap();
        assert!(!o.status.success());
        assert!(String::from_utf8_lossy(&o.stderr).contains("job_memory_gb"));
    }
    fs::write(
        &p,
        format!("{pool}limits={{systemd_scope=true,job_memory_gb=8}}\n"),
    )
    .unwrap();
    for (name, script) in [
        (
            "systemd-run",
            r#"#!/bin/sh
test "$1" != "--help" || { echo "  --expand-environment=BOOL"; exit; }
while test "$1" != "--"; do echo "$1" >> "$LAB/scope"; shift; done
shift
exec "$@"
"#,
        ),
        (
            "systemctl",
            r#"#!/bin/sh
echo "$@" >> "$LAB/systemctl"
case "$2" in show) cat "$LAB/result";; esac
"#,
        ),
    ] {
        let shim = l.dir.join("bin").join(name);
        fs::write(&shim, script).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let scope = || {
        let s = fs::read_to_string(l.dir.join("scope")).unwrap();
        fs::remove_file(l.dir.join("scope")).unwrap();
        s
    };
    fs::write(l.dir.join("result"), "success\n").unwrap();
    assert_eq!(l.ok(&["run", "check", "echo fine"]), "fine\n");
    let s = scope();
    assert!(s.contains("MemoryMax=8192M\n") && s.contains("MemorySwapMax=2048M\n"));
    // Another end is still the command's own.
    let o = l.cmd(&["run", "check", "exit 137"]).output().unwrap();
    assert_eq!(o.status.code(), Some(137));
    assert!(!String::from_utf8_lossy(&o.stderr).contains("MEMORY"));
    scope();
    fs::write(l.dir.join("result"), "oom-kill\n").unwrap();
    let o = l
        .cmd(&["run", "check", "--memory", "0.5", "exit 137"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(249));
    assert!(
        String::from_utf8_lossy(&o.stderr)
            .contains("OUT OF MEMORY: the job reached its limit of 0.5 GB on helper")
    );
    let s = scope();
    assert!(s.contains("MemoryMax=512M\n") && s.contains("MemorySwapMax=128M\n"));
    let unit = s.lines().find_map(|l| l.strip_prefix("--unit=")).unwrap();
    assert!(
        fs::read_to_string(l.dir.join("systemctl"))
            .unwrap()
            .contains(&format!("--user reset-failed {unit}\n"))
    );
    let how = l.json(&["ledger", "--jobs"]).to_string();
    assert!(how.contains("out of memory"), "{how}");
}

#[test]
fn inventory_cannot_be_staged_inside_a_project() {
    let l = Lab::new();
    let p = l.project.join("sensitive");
    fs::create_dir(&p).unwrap();
    fs::copy(l.dir.join("state/machines.toml"), p.join("machines.toml")).unwrap();
    fs::write(p.join("other"), "private").unwrap();
    let stage = l.dir.join("snapshot");
    for args in [
        vec!["stage", "test", stage.to_str().unwrap()],
        vec!["run", "test", "touch $LAB/executed"],
    ] {
        let result = l.cmd(&args).env("CFLEET_HOME", &p).output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("outside the project"));
    }
    assert!(!stage.exists());
    assert!(!l.dir.join("executed").exists());
}

#[test]
fn group_cleanup_survives_success_and_worker_death() {
    for kill in [false, true] {
        let l = Lab::new();
        let script = if kill {
            "echo $PPID > $LAB/pid; (sleep 1; touch $LAB/escaped) & wait"
        } else {
            "(sleep 1; touch $LAB/escaped) & true"
        };
        let job = l.start(&["run", "group", script]);
        if kill {
            l.until(|| {
                fs::read_to_string(l.dir.join("pid")).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
            });
            let pid: i32 = fs::read_to_string(l.dir.join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(pid > 1);
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            assert_eq!(job.code(), 255);
        } else {
            assert_eq!(job.code(), 0)
        }
        l.ok(&["run", "group", "true"]);
        thread::sleep(Duration::from_millis(1050));
        assert!(!l.dir.join("escaped").exists());
    }
}
#[test]
fn term_allows_cleanup_before_group_kill() {
    let l = Lab::new();
    let job = l.start(&[
        "here",
        "--",
        "sh",
        "-c",
        "trap 'sleep .4; touch saved; exit' TERM; touch ready; while :; do sleep .1; done",
    ]);
    l.until(|| l.project.join("ready").exists());
    l.ok(&["mine", "local", "--now"]);
    assert_eq!(job.code(), 250);
    assert!(l.project.join("saved").exists());
}
#[test]
fn disconnect_never_replays_an_unmarked_worker() {
    for reconnect in [true, false] {
        let l = Lab::new();
        l.worker();
        fs::write(l.dir.join("drop"), "").unwrap();
        if reconnect {
            fs::write(l.dir.join("reconnect"), "").unwrap()
        }
        let job = l.start(&["run", "once", "echo once >> $LAB/running; sleep 30"]);
        assert_eq!(job.code(), 255);
        assert_eq!(fs::read_to_string(l.dir.join("running")).unwrap(), "once\n");
        assert_eq!(
            l.json(&["ledger", "--jobs"])["jobs"][0]["how"],
            if reconnect { "disconnected" } else { "lost" }
        );
    }
}
#[test]
fn heartbeat_does_not_block_on_queue_writer() {
    let l = Lab::new();
    let job = l.start(&[
        "run",
        "contended",
        "echo x >> $LAB/count; while test ! -f $LAB/release; do sleep .1; done",
    ]);
    l.until(|| l.dir.join("count").exists());
    let lock = fs::File::open(l.dir.join("state/mutex")).unwrap();
    lock.lock().unwrap();
    thread::sleep(Duration::from_millis(10600));
    drop(lock);
    fs::write(l.dir.join("release"), "").unwrap();
    assert_eq!(job.code(), 0);
    assert_eq!(fs::read_to_string(l.dir.join("count")).unwrap(), "x\n");
    assert_eq!(l.json(&["ledger"])["attempts"], 1);
}
#[test]
fn snapshot_keeps_build_scripts_export_ignored_and_owned_paths() {
    let l = Lab::new();
    for path in [
        "scripts/build",
        "tests/source",
        "target",
        "out",
        "skip/owned",
        "skip/other",
    ] {
        let p = l.project.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "committed").unwrap();
    }
    fs::write(l.project.join(".gitattributes"), "tests export-ignore\n").unwrap();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nskip=['skip']\n[lanes]\ncheck=['skip/owned']\n",
    )
    .unwrap();
    l.git(&["init", "-q"]);
    l.git(&["add", "."]);
    l.git(&["commit", "-qm", "fixture"]);
    fs::write(l.project.join("skip/owned"), "edited").unwrap();
    fs::write(l.project.join("scripts/build"), "edited").unwrap();
    fs::write(l.project.join("private.key"), "ignored").unwrap();
    let dest = l.dir.join("dest");
    l.ok(&["stage", "check", dest.to_str().unwrap()]);
    for path in ["scripts/build", "tests/source", "target", "out"] {
        assert_eq!(fs::read_to_string(dest.join(path)).unwrap(), "committed");
    }
    assert_eq!(
        fs::read_to_string(dest.join("skip/owned")).unwrap(),
        "edited"
    );
    assert!(!dest.join("skip/other").exists());
    let output = l
        .cmd(&["stage", "all", l.dir.join("all").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("private.key"));
    success(output);
}
#[test]
fn drain_cannot_reserve_itself_with_permission() {
    let l = Lab::new();
    let script = "touch $LAB/started; while test ! -f $LAB/release; do sleep .05; done";
    fs::write(l.dir.join("release"), "").unwrap();
    l.ok(&["run", "example", script]);
    fs::remove_file(l.dir.join("release")).unwrap();
    fs::remove_file(l.dir.join("started")).unwrap();
    let log = l.dir.join("state/jobs.jsonl");
    let mut row: Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
    row["run_ms"] = 120000.into();
    fs::write(log, format!("{row}\n")).unwrap();
    l.ok(&["mine", "local", "--in", "1"]);
    let job = l.start(&[
        "run",
        "example",
        "-t",
        "1",
        "--allowed",
        "owner approved",
        script,
    ]);
    l.until(|| l.dir.join("started").exists());
    thread::sleep(Duration::from_millis(750));
    fs::write(l.dir.join("release"), "").unwrap();
    assert_eq!(job.code(), 0);
    assert_eq!(l.json(&["ledger"])["attempts"], 2);
}
#[test]
fn owner_delay_units_quick_inspection_and_word_arguments() {
    let l = Lab::new();
    assert_eq!(l.ok(&["run", "one", "echo", "a", "b"]), "a b\n");
    for (s, secs) in [("10", 600), ("3h", 10800), ("1.5h", 5400)] {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let v = l.json(&["mine", "local", "--in", s]);
        let deadline = v["mine"]["local"]["deadline"].as_u64().unwrap();
        assert!((deadline - start).abs_diff(secs * 1000) < 1000);
        assert!(
            v["mine"]["local"]["until"]
                .as_u64()
                .unwrap()
                .abs_diff(deadline + 7200000)
                < 1000
        );
    }
    l.ok(&["mine", "local", "--now"]);
    assert_eq!(l.start(&["run", "one", "--quick", "true"]).code(), 0);
}

#[test]
fn foreground_rule_holds_other_projects_before_upload() {
    let l = Lab::new();
    l.worker();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='first'\nlinux='.'\nplaying='test -f $LAB/playing'\n",
    )
    .unwrap();
    l.ok(&["run", "setup", "true"]);
    fs::write(l.project.join("cfleet.toml"), "name='second'\nlinux='.'\n").unwrap();
    fs::write(l.dir.join("transport"), "").unwrap();
    fs::write(l.dir.join("playing"), "").unwrap();
    let job = l.start(&[
        "run",
        "waiting",
        "--on",
        "helper",
        "--why",
        "fixture",
        "touch $LAB/started",
    ]);
    l.until(|| {
        fs::read_to_string(l.dir.join("state/state.json"))
            .is_ok_and(|s| s.contains("\"retry_after\":{\"helper\""))
    });
    assert!(!l.dir.join("started").exists());
    assert!(
        !fs::read_to_string(l.dir.join("transport"))
            .unwrap()
            .contains("rsync --server")
    );
    assert_eq!(l.json(&["ledger"])["attempts"], 1);
    fs::remove_file(l.dir.join("playing")).unwrap();
    assert_eq!(job.code(), 0);
    assert_eq!(l.json(&["ledger"])["attempts"], 2);
}
#[test]
fn parallel_lane_outputs_can_replace_managed_files() {
    let l = Lab::new();
    l.worker();
    let job = l.start(&[
        "run",
        "both",
        "--on",
        "helper",
        "--why",
        "fixture",
        "touch $LAB/ready; while ! test -f $LAB/done; do sleep .05; done; echo second > out/result",
    ]);
    l.until(|| l.dir.join("ready").exists());
    l.ok(&[
        "run",
        "both",
        "--on",
        "local",
        "--why",
        "fixture",
        "echo first > out/result",
    ]);
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(job.code(), 0);
    assert_eq!(
        fs::read_to_string(l.project.join("out/both/result")).unwrap(),
        "second\n"
    );
}
#[test]
fn direct_queue_handles_offline_and_aliases_of_a_directory() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(l.start(&["queue", "helper", "--", "true"]).code(), 75);
    let a = l.start(&[
        "queue",
        "local",
        "--no-gpu",
        "-t",
        "1",
        "--dir",
        ".",
        "--lane",
        "one",
        "--",
        "touch start; while ! test -f release; do sleep .05; done",
    ]);
    l.until(|| l.project.join("start").exists());
    let b = l.start(&[
        "queue",
        "local",
        "--no-gpu",
        "-t",
        "1",
        "--dir",
        l.project.to_str().unwrap(),
        "--lane",
        "two",
        "--",
        "touch second",
    ]);
    l.until(|| {
        l.json(&["status"])["machines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["running"] == 2)
    });
    thread::sleep(Duration::from_millis(350));
    assert!(!l.project.join("second").exists());
    fs::write(l.project.join("release"), "").unwrap();
    assert_eq!(a.code(), 0);
    assert_eq!(b.code(), 0);
}

#[test]
fn two_workers() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(
        &cfg,
        fs::read_to_string(&cfg).unwrap()
            + r#"
[machine.one]
os='macos'
ssh='fixture'
threads=2
[machine.two]
os='macos'
ssh='second'
threads=2
"#,
    )
    .unwrap();
    fs::create_dir(l.dir.join("second-worker")).unwrap();
    fs::write(l.dir.join("platform"), "Darwin arm64").unwrap();
    let dir = l.dir.join("state/workers/macos-aarch64");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(BIN, dir.join("cfleet")).unwrap();
    let place = |flags: &[&str]| {
        let mut args = vec!["mac", "example", "--needs", "mac", "--no-gpu"];
        args.extend(flags);
        args.push("echo \"$FLEET_MACHINE\"");
        let result = l.cmd(&args).output().unwrap();
        (
            result.status.code().unwrap(),
            String::from_utf8(result.stdout).unwrap(),
        )
    };
    let first = ["--on", "one", "--why", "fixture"];
    assert_eq!(place(&first), (0, "one\n".into()));
    l.ok(&["mine", "one", "--now"]);
    // Keep the pool independent of whether the host itself is a Mac.
    l.ok(&["mine", "local"]);
    assert_eq!(place(&[]), (0, "two\n".into()));
    assert_eq!(
        place(&["--on", "one", "--allowed", "permitted once"]),
        (0, "one\n".into())
    );
    assert_eq!(
        place(&["--on", "one", "--why", "inspect", "--quick"]),
        (0, "one\n".into())
    );
    assert_eq!(place(&[]), (0, "two\n".into()));
    l.ok(&["mine", "one", "--off"]);
    // A failed run leaves its build there, and a look elsewhere changes nothing.
    let goes = |lane: &str| {
        let args = ["where", "mac", lane, "--needs", "mac", "--no-gpu", "true"];
        l.json(&args)["goes"].clone()
    };
    let fail = [
        "mac", "broken", "--on", "two", "--why", "fixture", "--no-gpu", "exit 3",
    ];
    assert_eq!(l.cmd(&fail).output().unwrap().status.code(), Some(3));
    assert_eq!(goes("new"), "one");
    assert_eq!(goes("broken"), "two");
    l.ok(&[
        "mac", "broken", "--on", "one", "--why", "fixture", "--quick", "true",
    ]);
    assert_eq!(goes("broken"), "two");
    fs::write(l.dir.join("disconnect"), "").unwrap();
    assert_eq!(place(&first), (255, String::new()));
}

fn alive(tag: &str) -> usize {
    let out = Command::new("ps").args(["-axo", "args="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.trim() == format!("sleep {tag}"))
        .count()
}
#[test]
fn work_is_shared_between_machines_of_the_same_order() {
    let l = Lab::new();
    let (p, second) = l.second();
    let goes = || l.json(&["where", "run", "next", "true"])["goes"].clone();
    assert_eq!(goes(), "helper");
    let long = "until test -f $LAB/finish; do sleep .05; done";
    let first = l.start(&["run", "first", "-t", "1", long]);
    l.until(|| l.json(&["status"])["jobs"][0]["machine"] == "helper");
    assert_eq!(goes(), "second");
    l.ok(&["free", "helper"]);
    assert_eq!(goes(), "helper");
    l.ok(&["free", "auto"]);
    fs::write(&p, second.replace("order=-1", "order=1")).unwrap();
    assert_eq!(goes(), "local");
    fs::write(l.dir.join("finish"), "").unwrap();
    assert_eq!(first.code(), 0);
}

#[test]
fn a_lane_goes_back_to_the_machine_that_built_it() {
    let l = Lab::new();
    let (p, cfg) = l.second();
    let goes = |lane: &str| l.json(&["where", "run", lane, "true"])["goes"].clone();
    let ran = || l.ok(&["run", "next", "echo $CFLEET_MACHINE"]);
    let long = "until test -f $LAB/finish; do sleep .05; done";
    let busy = |lane: &str, threads: &str| {
        let job = l.start(&[
            "run", lane, "--on", "helper", "--why", "test", "-t", threads, long,
        ]);
        l.until(|| {
            let jobs = l.json(&["status"])["jobs"].clone();
            let mut jobs = jobs.as_array().unwrap().iter();
            jobs.any(|j| j["lane"] == lane && j["machine"] == "helper")
        });
        job
    };
    assert_eq!(ran(), "helper\n");
    let one = busy("one", "1");
    assert_eq!(goes("next"), "helper");
    assert_eq!(ran(), "helper\n");
    // One without a history goes by load.
    assert_eq!(goes("new"), "second");
    // Without room there it goes on at once.
    let two = busy("two", "2");
    assert_eq!(goes("next"), "second");
    let failed = l.cmd(&["run", "next", "exit 3"]).output().unwrap();
    assert_eq!(failed.status.code(), Some(3));
    fs::write(l.dir.join("finish"), "").unwrap();
    assert_eq!([one.code(), two.code()], [0, 0]);
    // The failed run left its build there. Helper is the first by name.
    assert_eq!(goes("new"), "helper");
    assert_eq!(goes("next"), "second");
    assert_eq!(ran(), "second\n");
    // What the owner says goes first.
    l.ok(&["free", "helper"]);
    assert_eq!(goes("next"), "helper");
    l.ok(&["free", "auto"]);
    l.ok(&["mine", "second"]);
    assert_eq!(goes("next"), "helper");
    l.ok(&["mine", "second", "--off"]);
    l.ok(&["avoid", "second", "--why", "test"]);
    assert_eq!(goes("next"), "helper");
    l.ok(&["avoid", "second", "--off"]);
    assert_eq!(goes("next"), "second");
    fs::write(&p, cfg.replacen("order=-1", "order=-2", 1)).unwrap();
    assert_eq!(goes("next"), "helper");
}
#[test]
fn work_goes_where_it_ends_first() {
    let l = Lab::new();
    let (p, cfg) = l.second();
    let cfg = cfg.replace("by_speed=false\n", "");
    fs::write(&p, &cfg).unwrap();
    // Six commands of two kinds that ran on both machines. Each machine is
    // quick at one of them.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut log = String::new();
    for (kind, quick) in [("cargo test", "second"), ("scripts/draw", "helper")] {
        for (n, machine) in (0..6).flat_map(|n| [(n, "helper"), (n, "second")]) {
            let run = if machine == quick { 60_000 } else { 240_000 };
            log += &serde_json::json!({
                "id":"","project":"work","lane":"old","label":"","who":null,
                "eligible":["helper","second"],"want":1,"gpu":false,"alone":false,
                "owner":false,"here":false,"queued":now-run,"started":now-run,
                "machine":machine,"threads":1,"attempt":1,"reserved":null,"why":null,
                "fingerprint":"","family":format!("{kind} {n}"),"kind":kind,"files":"x",
                "retry_after":{},"ended":now,"how":"passed","code":0,"send_ms":0,
                "fetch_ms":0,"run_ms":run,"cpu_ms":run,"others":0.0
            })
            .to_string();
            log += "\n";
        }
    }
    fs::write(l.dir.join("state/jobs.jsonl"), log).unwrap();
    let plan = |command: &str| l.json(&["where", "run", "new", command]);
    assert_eq!(plan("cargo test --new")["goes"], "second");
    assert_eq!(plan("scripts/draw 7")["goes"], "helper");
    let machines = plan("cargo test --new")["machines"].clone();
    let of = |name: &str| {
        let mut rows = machines.as_array().unwrap().iter();
        rows.find(|m| m["name"] == name).unwrap().clone()
    };
    assert_eq!(of("second")["basis"], "rough");
    assert!(of("second")["finish"].as_u64() < of("helper")["finish"].as_u64());
    let text = l.ok(&["where", "run", "new", "cargo test --new"]);
    assert!(text.contains("a rough guess from similar work"), "{text}");
    // Faster goes before a lower order, and the owner's word before that.
    let ranked = cfg.replacen("order=-1", "order=-2", 1);
    fs::write(&p, &ranked).unwrap();
    assert_eq!(plan("cargo test --new")["goes"], "second");
    l.ok(&["free", "helper"]);
    assert_eq!(plan("cargo test --new")["goes"], "helper");
    l.ok(&["free", "auto"]);
    l.ok(&["avoid", "second", "--why", "test"]);
    assert_ne!(plan("cargo test --new")["goes"], "second");
    l.ok(&["avoid", "second", "--off"]);
    fs::write(&p, format!("by_speed=false\n{ranked}")).unwrap();
    assert_eq!(plan("cargo test --new")["goes"], "helper");
    // What the project calls a kind is one.
    fs::write(&p, &cfg).unwrap();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\n[kinds]\n'cargo test'='^mine '\n",
    )
    .unwrap();
    assert_eq!(plan("mine 1")["goes"], "second");
}
#[test]
fn records_say_what_ran_and_how_busy_the_rest_was() {
    let l = Lab::new();
    l.worker();
    l.ok(&["run", "one", "sleep .3; sh -c 'echo secret-word'"]);
    let log = fs::read_to_string(l.dir.join("state/jobs.jsonl")).unwrap();
    let r: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(r["kind"], "sleep");
    assert!(r["others"].as_f64().is_some_and(|n| n >= 0.), "{r}");
    assert!(!log.contains("secret-word"));
}
#[test]
fn a_quick_look_goes_where_the_lane_is() {
    let l = Lab::new();
    let (p, cfg) = l.second();
    fs::write(l.project.join("value"), "original").unwrap();
    l.ok(&["run", "next", "--on", "second", "--why", "test", "true"]);
    let look = ["run", "next", "--quick", "cat value"];
    assert_eq!(l.ok(&look), "original");
    // Not even a lower order or the owner's word put the files elsewhere.
    fs::write(&p, cfg.replacen("order=-1", "order=-2", 1)).unwrap();
    l.ok(&["free", "helper"]);
    assert_eq!(l.ok(&look), "original");
    l.ok(&["free", "auto"]);
    fs::write(&p, cfg).unwrap();
    // A look elsewhere doesn't take the lane along.
    l.ok(&[
        "run", "next", "--on", "helper", "--why", "test", "--quick", "true",
    ]);
    assert_eq!(l.json(&["where", "run", "next", "true"])["goes"], "second");
    // It waits for its machine.
    let long = "until test -f $LAB/finish; do sleep .05; done";
    let alone = l.start(&[
        "run", "alone", "--on", "second", "--why", "test", "--alone", long,
    ]);
    l.until(|| l.json(&["status"])["jobs"][0]["machine"] == "second");
    let plan = l.json(&["where", "run", "next", "--quick", "cat value"]);
    assert!(plan["goes"].is_null());
    assert_eq!(plan["eligible"], serde_json::json!(["second"]));
    assert_eq!(plan["excluded"]["helper"], "the lane's files are on second");
    let waits = l.start(&look);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 2);
    fs::write(l.dir.join("finish"), "").unwrap();
    assert_eq!([alone.code(), waits.code()], [0, 0]);
}

#[test]
fn children_in_their_own_process_group_end_with_the_job() {
    let l = Lab::new();
    l.worker();
    // timeout(1) moves itself and its child out of the shell's group. Perl is
    // on every supported system and does the same.
    let away = |tag: &str| format!("perl -e 'setpgrp(0,0); system(\"sleep\",\"{tag}\")'; true");
    // The owner takes the machine.
    let tag = format!("61.{}", std::process::id());
    let job = l.start(&["run", "own", "--on", "helper", "--why", "test", &away(&tag)]);
    l.until(|| alive(&tag) == 1);
    l.ok(&["mine", "helper", "--now"]);
    l.until(|| alive(&tag) == 0);
    drop(job);
    l.ok(&["mine", "helper", "--off"]);
    // The caller gives up.
    let tag = format!("62.{}", std::process::id());
    let job = l.start(&["run", "own", &away(&tag)]);
    l.until(|| alive(&tag) == 1);
    unsafe { libc::kill(job.0.id() as i32, libc::SIGTERM) };
    assert_eq!(job.code(), 143);
    assert_eq!(alive(&tag), 0);
    // The worker is killed outright, and its watchdog cleans up.
    let tag = format!("63.{}", std::process::id());
    let note = l.dir.join("leader");
    let cmd = format!("echo $PPID > '{}'; {}", note.display(), away(&tag));
    let job = l.start(&["run", "own", "--on", "helper", "--why", "test", &cmd]);
    l.until(|| alive(&tag) == 1);
    let worker: i32 = fs::read_to_string(note).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(worker, libc::SIGKILL) };
    l.until(|| alive(&tag) == 0);
    drop(job);
}
#[test]
fn a_worker_that_is_shut_down_did_not_finish_the_job() {
    let l = Lab::new();
    l.worker();
    let note = l.dir.join("leader");
    let cmd = format!("echo $PPID > '{}'; sleep 20", note.display());
    let job = l.start(&["run", "own", "--on", "helper", "--why", "test", &cmd]);
    l.until(|| fs::read_to_string(&note).is_ok_and(|s| s.ends_with('\n')));
    let worker: i32 = fs::read_to_string(note).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(worker, libc::SIGTERM) };
    assert_eq!(job.code(), 255);
}
#[test]
fn nested_caches_stay_and_source_folders_named_target_are_sent() {
    let l = Lab::new();
    l.worker();
    for (path, text) in [
        ("ios/a.swift", "a"),
        ("src/target/mod.rs", "mod"),
        ("crates/x/target/CACHEDIR.TAG", "Signature"),
        ("crates/x/target/debug/big", "made here"),
        ("crates/x/lib.rs", "lib"),
        ("old/gone", "x"),
    ] {
        let p = l.project.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let made = "mkdir -p ios/build crates/x/target old/build; echo o > ios/build/x.o; echo Signature > crates/x/target/CACHEDIR.TAG; echo l > crates/x/target/lib.o; echo b > old/build/b";
    for machine in ["helper", "local"] {
        fs::create_dir_all(l.project.join("old")).unwrap();
        fs::write(l.project.join("old/gone"), "x").unwrap();
        let run = |cmd: &str| l.ok(&["run", "a", "--on", machine, "--why", "test", cmd]);
        run(&format!(
            "test -f src/target/mod.rs && test ! -e crates/x/target/debug && {made}"
        ));
        fs::remove_dir_all(l.project.join("old")).unwrap();
        run("cat ios/build/x.o crates/x/target/lib.o && test ! -e old/gone");
    }
    // The same for a lane that sends the last commit.
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\n[lanes]\nc=[]\n",
    )
    .unwrap();
    l.git(&["init", "-q"]);
    l.git(&["add", "ios", "src", "cfleet.toml"]);
    l.git(&["commit", "-qm", "x"]);
    l.ok(&["run", "c", "test -f src/target/mod.rs"]);
}
#[test]
fn skipped_paths_on_the_worker_are_its_own() {
    let l = Lab::new();
    l.worker();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nskip=['assets/made','build-*']\n",
    )
    .unwrap();
    fs::create_dir_all(l.project.join("assets/made")).unwrap();
    fs::write(l.project.join("assets/made/here"), "x").unwrap();
    l.ok(&[
        "run",
        "a",
        "test ! -e assets/made/here; mkdir -p assets/made build-x other-x; echo there | tee assets/made/there build-x/there other-x/there",
    ]);
    l.ok(&[
        "run",
        "a",
        "cat assets/made/there build-x/there && test ! -e other-x",
    ]);
    // What means something to rsync is part of a name here.
    let toml = r"name='work'
linux='.'
skip=['cache[1]','a\b','c\d-*','e**f']
";
    fs::write(l.project.join("cfleet.toml"), toml).unwrap();
    l.ok(&[
        "run",
        "a",
        r#"mkdir 'cache[1]' 'a\b' 'c\d-1' e-f cache1 && for d in *; do test ! -d "$d" || touch "$d/made"; done"#,
    ]);
    l.ok(&[
        "run",
        "a",
        r"ls 'cache[1]/made' 'a\b/made' 'c\d-1/made' e-f/made && test ! -e cache1",
    ]);
    // One character can be several bytes.
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nskip=['sub/c?']\n",
    )
    .unwrap();
    fs::create_dir(l.project.join("sub")).unwrap();
    fs::write(l.project.join("sub/file"), "").unwrap();
    l.ok(&[
        "run",
        "a",
        "mkdir sub/cé sub/cab; touch sub/cé/made sub/cab/made",
    ]);
    l.ok(&["run", "a", "test -e sub/cé/made && test ! -e sub/cab"]);
    // However many there are.
    l.ok(&["run", "a", "for i in $(seq 1100); do mkdir sub/é$i; done"]);
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nskip=['sub/?*']\n",
    )
    .unwrap();
    l.ok(&[
        "run",
        "a",
        "for i in $(seq 1100); do mkdir -p sub/é$i; done",
    ]);
    l.ok(&["run", "a", "test $(ls sub | wc -l) -ge 1100"]);
}
#[test]
fn unchanged_inputs_are_not_copied_again_and_changes_always_arrive() {
    use std::os::unix::fs::MetadataExt;
    let l = Lab::new();
    l.worker();
    for i in 0..50 {
        fs::write(l.project.join(format!("f{i}")), format!("{i}")).unwrap();
    }
    l.ok(&["run", "a", "true"]);
    let mirrors = l.dir.join("remote/.cache/cfleet/mirrors");
    let mirror = fs::read_dir(mirrors)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("f1").exists())
        .unwrap();
    let inode = |n: &str| {
        let m = mirror.join(n).metadata().unwrap();
        (m.ino(), m.mtime(), m.mtime_nsec())
    };
    let (kept, was) = (inode("f1"), inode("f2"));
    // Same size, and the old date put back: only the change time tells.
    let path = l.project.join("f2");
    let date = path.metadata().unwrap().modified().unwrap();
    fs::write(&path, "Z").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(date)
        .unwrap();
    // A job that edits its own inputs in place doesn't change the next job's.
    assert_eq!(l.ok(&["run", "a", "cat f2; echo changed > f3"]), "Z");
    assert_eq!(l.ok(&["run", "a", "cat f2 f3"]), "Z3");
    assert_eq!(inode("f1"), kept);
    assert_ne!(inode("f2"), was);
    assert_eq!(fs::read_to_string(l.project.join("f3")).unwrap(), "3");
    // The store survives a snapshot that its owner edits.
    let stage = l.dir.join("mine");
    l.ok(&["stage", "a", stage.to_str().unwrap()]);
    fs::write(stage.join("f1"), "edited").unwrap();
    assert_eq!(l.ok(&["run", "a", "cat f1"]), "1");
}
// What Make and Cargo go by: a changed input is newer than what was built from
// the old one, and nothing else is. Also when an older content comes back.
#[test]
fn a_build_kept_on_the_worker_notices_changed_inputs() {
    let l = Lab::new();
    l.worker();
    let build = "for f in a b; do if [ ! -e build/$f ] || [ $f -nt build/$f ]; then \
                 echo built $f; cp $f build/$f; fi; done; cat build/a build/b";
    let build = format!("mkdir -p build; {build}");
    fs::write(l.project.join("a"), "one\n").unwrap();
    fs::write(l.project.join("b"), "same\n").unwrap();
    let run = || l.ok(&["run", "a", &build]).trim().to_owned();
    assert_eq!(run(), "built a\nbuilt b\none\nsame");
    assert_eq!(run(), "one\nsame");
    fs::write(l.project.join("a"), "two\n").unwrap();
    assert_eq!(run(), "built a\ntwo\nsame");
    fs::write(l.project.join("a"), "one\n").unwrap();
    assert_eq!(run(), "built a\none\nsame");
    // A lane that starts with another one's build doesn't trust it blindly.
    fs::write(l.project.join("cfleet.toml"), "name='demo'\nseed='build'\n").unwrap();
    fs::write(l.project.join("a"), "six\n").unwrap();
    let seeded = l.ok(&["run", "b", &format!("test -e build/a; {build}")]);
    assert!(seeded.trim().ends_with("six\nsame"), "{seeded}");
}
#[test]
fn commits_of_a_project_inside_a_repository() {
    let l = Lab::new();
    let sub = l.project.join("apps/one");
    fs::create_dir_all(sub.join("src")).unwrap();
    fs::write(
        sub.join("cfleet.toml"),
        "name='one'\nallow_private=['src/test.pem']\n[lanes]\nc=[]\nd=['src/a']\n",
    )
    .unwrap();
    fs::write(sub.join("src/a"), "committed").unwrap();
    fs::write(sub.join("src/test.pem"), "fixture").unwrap();
    fs::write(sub.join("src/other.pem"), "private").unwrap();
    symlink("a", sub.join("src/link")).unwrap();
    l.git(&["init", "-q"]);
    l.git(&["add", "."]);
    l.git(&["commit", "-qm", "x"]);
    fs::write(sub.join("src/a"), "edited").unwrap();
    let run = |lane: &str| {
        let o = l
            .cmd(&[
                "run",
                lane,
                "cat src/link; cat src/test.pem; test ! -e src/other.pem",
            ])
            .current_dir(&sub)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&o.stderr).contains("other.pem"));
        success(o)
    };
    for _ in 0..2 {
        assert_eq!(run("c"), "committedfixture");
        assert_eq!(run("d"), "editedfixture");
    }
}
#[test]
fn builds_do_not_pass_as_a_quick_look() {
    let l = Lab::new();
    l.ok(&["run", "a", "true"]);
    l.ok(&["mine", "local"]);
    l.ok(&["run", "a", "--quick", "echo look"]);
    let job = l.start(&["here", "--quick", "--", "echo", "cargo", "build"]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 1);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(l.json(&["status"])["machines"][0]["running"], 0);
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(job.code(), 0);
}
#[test]
fn exclusive_jobs_follow_each_other_directly() {
    let l = Lab::new();
    let log = l.dir.join("order");
    let gate = l.dir.join("gate");
    let step = |name: &str| format!("echo {name} >> '{}'", log.display());
    let first = l.start(&[
        "run",
        "one",
        "--alone",
        &format!(
            "until test -f '{}'; do sleep .05; done; {}",
            gate.display(),
            step("first")
        ),
    ]);
    l.until(|| l.json(&["status"])["machines"][0]["running"] == 1);
    let queued = |n: usize| l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == n);
    let plain = l.start(&["run", "two", &step("plain")]);
    queued(2);
    let next = l.start(&["run", "three", "--alone", &step("next")]);
    queued(3);
    let owner = l.start(&["run", "four", "--owner", &step("owner")]);
    queued(4);
    fs::write(gate, "").unwrap();
    for j in [first, plain, next, owner] {
        assert_eq!(j.code(), 0);
    }
    let order = fs::read_to_string(log).unwrap();
    assert!(order.starts_with("first\nowner\n"), "{order}");
}
#[test]
fn a_row_of_exclusive_jobs_passes_an_earlier_ordinary_one() {
    let l = Lab::new();
    let log = l.dir.join("order");
    let gate = l.dir.join("gate");
    let step = |name: &str| format!("echo {name} >> '{}'", log.display());
    let first = l.start(&[
        "run",
        "one",
        "--alone",
        &format!(
            "until test -f '{}'; do sleep .05; done; {}",
            gate.display(),
            step("first")
        ),
    ]);
    l.until(|| l.json(&["status"])["machines"][0]["running"] == 1);
    let queued = |n: usize| l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == n);
    let plain = l.start(&["run", "two", &step("plain")]);
    queued(2);
    let next = l.start(&["run", "three", "--alone", &step("next")]);
    queued(3);
    fs::write(gate, "").unwrap();
    for j in [first, plain, next] {
        assert_eq!(j.code(), 0);
    }
    assert_eq!(fs::read_to_string(log).unwrap(), "first\nnext\nplain\n");
}
#[test]
fn a_machine_that_does_not_answer_is_left_alone_by_the_next_job() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(l.ok(&["run", "a", "echo $CFLEET_MACHINE"]), "local\n");
    let calls = || {
        fs::read_to_string(l.dir.join("transport"))
            .unwrap()
            .lines()
            .count()
    };
    let before = calls();
    assert_eq!(l.ok(&["run", "b", "echo $CFLEET_MACHINE"]), "local\n");
    assert_eq!(calls(), before);
    assert_eq!(l.json(&["ledger"])["attempts"], 2);
    // Asked for by name it is tried all the same.
    fs::remove_file(l.dir.join("offline")).unwrap();
    assert_eq!(
        l.ok(&[
            "run",
            "a",
            "--on",
            "helper",
            "--why",
            "test",
            "echo $CFLEET_MACHINE"
        ]),
        "helper\n"
    );
}
#[test]
fn a_machine_whose_connection_keeps_dropping_rests() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("drop"), "").unwrap();
    fs::write(l.dir.join("reconnect"), "").unwrap();
    let running = l.dir.join("running");
    let drops = |lane: &str| {
        let _ = fs::remove_file(&running);
        let job = l.start(&["run", lane, "touch $LAB/running; sleep 30"]);
        assert_eq!(job.code(), 255);
    };
    let state = l.dir.join("state/state.json");
    let read = || serde_json::from_str::<Value>(&fs::read_to_string(&state).unwrap()).unwrap();
    // As if the last drop was ten minutes ago.
    let later = || {
        let mut s = read();
        for t in s["drops"]["helper"].as_array_mut().unwrap() {
            *t = (t.as_u64().unwrap() - 600_000).into();
        }
        fs::write(&state, s.to_string()).unwrap();
    };
    drops("one");
    assert!(read()["down"]["helper"].is_null(), "one drop can be chance");
    // Another job that was lost with it is the same drop.
    drops("two");
    assert!(read()["down"]["helper"].is_null());
    later();
    drops("three");
    assert!(read()["down"]["helper"].is_number());
    assert_eq!(
        l.ok(&["run", "four", "echo $CFLEET_MACHINE"]).trim(),
        "local"
    );
    // A job that may go nowhere else waits as long, and says why.
    later();
    let cfg = l.dir.join("state/machines.toml");
    fs::write(&cfg, fs::read_to_string(&cfg).unwrap() + "leaves=true\n").unwrap();
    fs::remove_file(&running).unwrap();
    let pinned = "touch $LAB/running; sleep 30";
    let _job = l.start(&["run", "five", "--on", "helper", "--why", "test", pinned]);
    let job = || l.api("status")["jobs"][0].clone();
    l.until(|| job()["waiting_for"][0]["code"] == "unstable");
    assert_eq!(job()["attempt"], 1);
    let s = read();
    let wait = s["jobs"][0]["retry_after"]["helper"].as_u64().unwrap()
        - s["drops"]["helper"][2].as_u64().unwrap();
    assert!((600_000..660_000).contains(&wait), "{wait}");
}
#[cfg(target_os = "linux")]
#[test]
fn here_reads_the_callers_terminal() {
    // A terminal with job control: a background group that reads it is stopped.
    let l = Lab::new();
    // Keeping what failed jobs print must not take it away from the job.
    keeping(&l, 16);
    let script = l.dir.join("ask.sh");
    fs::write(
        &script,
        format!("'{BIN}' here -- sh -c 'read x; test -t 1 && echo got=$x'\n"),
    )
    .unwrap();
    let mut c = l.cmd(&[]);
    let mut full = Command::new("timeout");
    full.args(["-k1", "10", "script", "-qec"])
        .arg(format!("bash -i '{}'", script.display()))
        .arg("/dev/null")
        .env_clear()
        .current_dir(&l.project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    for (k, v) in c.args(["x"]).get_envs() {
        full.env(k, v.unwrap());
    }
    let mut child = full.spawn().unwrap();
    use std::io::Write;
    let mut input = child.stdin.take().unwrap();
    thread::sleep(Duration::from_millis(700));
    input.write_all(b"hello\n").unwrap();
    let out = child.wait_with_output().unwrap();
    drop(input);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("got=hello"), "{text}");
}

fn fixes(v: &Value, state: &str) -> Vec<String> {
    let checks = v["checks"].as_array().unwrap();
    checks
        .iter()
        .filter(|c| c["state"] == state)
        .map(|c| format!("{}: {}", c["check"].as_str().unwrap(), c["fix"]))
        .collect()
}
#[test]
fn a_machine_is_added_once_and_only_if_it_works() {
    let l = Lab::new();
    let pool = l.dir.join("state/machines.toml");
    // What a person wrote stays as it is.
    let mine = format!("# mine\n{}", fs::read_to_string(&pool).unwrap());
    fs::write(&pool, &mine).unwrap();
    let add = |args: &[&str]| {
        let args = [&["add", "--json"], args].concat();
        let o = l.cmd(&args).output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
        (o.status.code().unwrap(), v)
    };
    fs::write(l.dir.join("offline"), "").unwrap();
    let (code, v) = add(&["fixture"]);
    assert_eq!((code, &v["added"]), (1, &Value::Bool(false)));
    assert!(fixes(&v, "failed")[0].contains("ssh -v fixture"), "{v}");
    fs::remove_file(l.dir.join("offline")).unwrap();
    assert_eq!(add(&["-oProxyCommand=x"]).0, 2);
    assert_eq!(add(&["a b"]).0, 1);
    let (code, v) = add(&["fixture", "--dry-run", "--threads", "3"]);
    assert_eq!((code, &v["added"]), (0, &Value::Bool(false)));
    assert!(v["entry"].as_str().unwrap().contains("threads = 3"));
    assert!(!l.dir.join("remote/.cache").exists());
    assert_eq!(fs::read_to_string(&pool).unwrap(), mine);
    let (code, v) = add(&["fixture", "--name", "local"]);
    assert_eq!((code, v), (1, Value::Null));
    let (code, v) = add(&["fixture", "--name", "helper", "--threads", "3"]);
    assert_eq!((code, &v["added"]), (0, &Value::Bool(true)), "{v}");
    let text = fs::read_to_string(&pool).unwrap();
    assert!(text.starts_with(mine.trim_end()));
    let (code, v) = add(&["fixture"]);
    assert_eq!((code, &v["added"]), (0, &Value::Bool(false)));
    assert_eq!(v["name"], "helper");
    assert_eq!(fs::read_to_string(&pool).unwrap(), text);
    let job = [
        "run",
        "a",
        "--on",
        "helper",
        "--why",
        "t",
        "echo $CFLEET_MACHINE",
    ];
    assert_eq!(l.ok(&job), "helper\n");
    // The first machine also makes the list.
    fs::remove_file(&pool).unwrap();
    assert_eq!(add(&["fixture"]).0, 0);
    assert_eq!(l.json(&["status"])["machines"].as_array().unwrap().len(), 2);
}
#[test]
fn doctor_finds_what_is_wrong_with_every_machine() {
    let l = Lab::new();
    l.worker();
    let doctor = |args: &[&str]| {
        let args = [&["doctor", "--json"], args].concat();
        let o = l.cmd(&args).output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["ok"], o.status.success());
        v
    };
    let v = doctor(&[]);
    assert!(fixes(&v, "failed").is_empty(), "{v}");
    let other = if cfg!(target_os = "macos") {
        "Linux x86_64"
    } else {
        "Darwin arm64\ncores 4\ntool rsync\ntool shasum\ntool zsh\nbattery"
    };
    fs::write(l.dir.join("platform"), other).unwrap();
    fs::write(l.dir.join("offline"), "").unwrap();
    assert_eq!(fixes(&doctor(&["helper"]), "failed").len(), 1);
    assert!(fixes(&doctor(&["--local"]), "failed").is_empty());
    assert!(fixes(&doctor(&["local"]), "failed").is_empty());
    let v = l.json(&["status", "--probe", "helper"]);
    assert!(
        v["machines"][0]["problem"]
            .as_str()
            .unwrap()
            .contains("ssh -v")
    );
}
#[test]
fn an_archive_brings_the_builds_for_other_platforms() {
    let l = Lab::new();
    let (os, arch, uname) = if cfg!(target_os = "macos") {
        ("linux", "x86_64", "Linux x86_64")
    } else {
        ("macos", "aarch64", "Darwin arm64")
    };
    l.worker_os(os);
    fs::write(l.dir.join("platform"), uname).unwrap();
    let archive = l.dir.join("archive");
    let build = archive.join(format!("workers/{os}-{arch}"));
    fs::create_dir_all(&build).unwrap();
    fs::copy(BIN, archive.join("cfleet")).unwrap();
    fs::copy(BIN, build.join("cfleet")).unwrap();
    let run = |bin: &Path, args: &[&str]| {
        let base = l.cmd(args);
        let mut c = Command::new(bin);
        c.env_clear()
            .envs(base.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .current_dir(&l.project)
            .args(args);
        c.output().unwrap()
    };
    let job = [
        "run", "a", "--on", "helper", "--why", "t", "--lid-ok", "echo hi",
    ];
    let missing = run(Path::new(BIN), &job);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("without a build"));
    assert_eq!(success(run(&archive.join("cfleet"), &job)), "hi\n");
    let prefix = l.dir.join("prefix");
    let install = ["install", "--prefix", prefix.to_str().unwrap()];
    success(run(&archive.join("cfleet"), &install));
    fs::remove_dir_all(&archive).unwrap();
    assert_eq!(success(run(&prefix.join("bin/cfleet"), &job)), "hi\n");
}
#[test]
fn a_skip_may_have_wildcards() {
    let l = Lab::new();
    for f in [
        "build-a/x",
        "build-b/deep/x",
        "builder/x",
        "src/build-a/x",
        "docs/é1/x",
        "docs/10/x",
    ] {
        let f = l.project.join(f);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, "x").unwrap();
    }
    // A link out of the project is refused, unless it is skipped.
    std::os::unix::fs::symlink("/usr/bin/true", l.project.join("build-a/tool")).unwrap();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='demo'\nskip=['build-*','docs/?1']\n",
    )
    .unwrap();
    let to = l.dir.join("staged");
    let v = l.json(&["stage", "a", to.to_str().unwrap()]);
    assert_eq!(v["skip_matches_nothing"], serde_json::json!([]));
    for (f, sent) in [
        ("build-a", false),
        ("build-b", false),
        ("docs/é1", false),
        ("docs/10/x", true),
        ("builder/x", true),
        ("src/build-a/x", true),
    ] {
        assert_eq!(to.join(f).exists(), sent, "{f}");
    }
}
#[test]
fn a_skip_that_keeps_nothing_back_is_reported() {
    let l = Lab::new();
    fs::create_dir(l.project.join("private")).unwrap();
    fs::write(l.project.join("private/a"), "secret").unwrap();
    let stage = |skip: &str, to: &str| {
        let text = format!("name='demo'\nskip=[{skip}]\n");
        fs::write(l.project.join("cfleet.toml"), text).unwrap();
        l.json(&["stage", "a", l.dir.join(to).to_str().unwrap()])
    };
    let v = stage("'privat','private/b*','Private','privat*e?'", "one");
    assert_eq!(v["skip_matches_nothing"].as_array().unwrap().len(), 4);
    assert!(v["files"].to_string().contains("private/a"));
    let v = stage("'./private/'", "two");
    assert_eq!(v["skip_matches_nothing"], serde_json::json!([]));
    assert!(!v.to_string().contains("private/a"));
    let text = "name='demo'\nskip=['a/../private']\n";
    fs::write(l.project.join("cfleet.toml"), text).unwrap();
    assert!(
        !l.cmd(&["run", "a", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
}
#[test]
fn guides_and_manifest_are_usable() {
    let l = Lab::new();
    assert!(l.ok(&["guide"]).contains("cfleet guide setup"));
    assert!(l.ok(&["guide", "setup"]).contains("cfleet add"));
    let odd = l.dir.join("My app.v2");
    fs::create_dir(&odd).unwrap();
    let run = |args: &[&str]| success(l.cmd(args).current_dir(&odd).output().unwrap());
    run(&["init", "--project"]);
    assert_eq!(run(&["run", "a", "echo hi"]), "hi\n");
    // The suggestions in the manifest are valid settings.
    let p = odd.join("cfleet.toml");
    let text = fs::read_to_string(&p).unwrap();
    fn on(l: &str) -> Option<&str> {
        l.strip_prefix("# ")
            .filter(|l| l.contains('=') || l.starts_with('['))
    }
    let text: Vec<_> = text.lines().map(|l| on(l).unwrap_or(l)).collect();
    fs::write(&p, text.join("\n")).unwrap();
    assert_eq!(run(&["run", "a", "echo hi"]), "hi\n");
}

// The clamp is a program of the system, so only a real Mac tells whether it runs.
#[cfg(target_os = "macos")]
#[test]
fn a_job_is_clamped_while_the_owner_is_active() {
    let l = Lab::new();
    let p = l.dir.join("state/machines.toml");
    let pool = fs::read_to_string(&p).unwrap();
    let out = |limits: &str| {
        fs::write(
            &p,
            format!("{pool}limits={{away_secs=999999999{limits}}}\n"),
        )
        .unwrap();
        let priority = "ps -o pri= -p $$; exit 3";
        let o = l
            .cmd(&["here", "--lid-ok", "--", "/bin/sh", "-c", priority])
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(3), "{o:?}");
        let s = String::from_utf8(o.stdout).unwrap();
        s.trim().parse::<i32>().unwrap()
    };
    assert!(out(",qos='background'") < out(""));
}

// Every field has to be described, and every described field has to be there.
fn matches_schema(all: &Value, schema: &Value, v: &Value, at: &str) {
    let schema = match schema["$ref"].as_str() {
        Some(r) => all.pointer(&r[1..]).unwrap(),
        None => schema,
    };
    let kind = match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_u64() || n.is_i64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let fits = |t: &Value| t == kind || t == "number" && kind == "integer";
    let types = &schema["type"];
    assert!(
        fits(types) || types.as_array().is_some_and(|l| l.iter().any(fits)),
        "{at}: {v} isn't {types}"
    );
    if let Some(list) = schema["enum"].as_array() {
        assert!(list.contains(v), "{at}: {v} isn't in {list:?}")
    }
    if schema["format"] == "date-time" && !v.is_null() {
        let s = v.as_str().unwrap();
        assert!(s.len() == 20 && s.ends_with('Z'), "{at}: {s}")
    }
    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
        matches_schema(all, &schema["items"], item, &format!("{at}[{i}]"))
    }
    if let Some(fields) = v.as_object() {
        if let Some(each) = schema.get("additionalProperties") {
            for (k, item) in fields {
                matches_schema(all, each, item, &format!("{at}.{k}"))
            }
            return;
        }
        let known = schema["properties"].as_object().unwrap();
        for (k, item) in fields {
            let s = known
                .get(k)
                .unwrap_or_else(|| panic!("{at}.{k} isn't described"));
            matches_schema(all, s, item, &format!("{at}.{k}"))
        }
        for k in schema["required"].as_array().unwrap() {
            assert!(fields.contains_key(k.as_str().unwrap()), "{at}: no {k}")
        }
    }
}
impl Lab {
    /// A document of the API, checked against its description.
    fn api(&self, path: &str) -> Value {
        let doc: Value = serde_json::from_str(&self.ok(&["api", path])).unwrap();
        described(&doc, path);
        doc
    }
}
fn described(doc: &Value, path: &str) {
    let all: Value = serde_json::from_str(include_str!("../src/openapi.json")).unwrap();
    let path = path.split('?').next().unwrap();
    let path = if path.starts_with("machines/") {
        "machines/{name}"
    } else {
        path
    };
    let op = &all["paths"][format!("/api/v1/{path}")]["get"];
    let schema = &op["responses"]["200"]["content"]["application/json"]["schema"];
    assert!(schema.is_object(), "{path} isn't described");
    matches_schema(&all, schema, doc, path);
}
struct Server {
    process: Running,
    address: String,
    info: Value,
}
impl Server {
    fn new(l: &Lab, more: &[&str]) -> Self {
        let mut args = vec!["serve", "--json", "--every", "2"];
        if !more.contains(&"--listen") {
            args.extend(["--listen", "127.0.0.1:0"]);
        }
        args.extend(more);
        let mut process = l.start(&args);
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(process.0.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let info: Value = serde_json::from_str(&line).unwrap();
        let url = info["url"].as_str().unwrap();
        let url = url.replace("0.0.0.0", "127.0.0.1");
        let address = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        Self {
            address: address.into(),
            process,
            info,
        }
    }
    fn open(&self, request: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(&self.address).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        s
    }
    fn raw(&self, request: &str) -> (u16, String, String) {
        use std::io::Read;
        let mut text = String::new();
        self.open(request).read_to_string(&mut text).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), head.into(), body.into())
    }
    fn ask(&self, path: &str, headers: &str) -> (u16, String, String) {
        self.raw(&format!("GET {path} HTTP/1.1\r\n{headers}\r\n"))
    }
    fn get(&self, path: &str) -> Value {
        let (code, _, body) = self.ask(&format!("/api/v1/{path}"), "Host: localhost\r\n");
        assert_eq!(code, 200, "{path}: {body}");
        let doc = serde_json::from_str(&body).unwrap();
        described(&doc, path);
        doc
    }
}
#[test]
fn api_describes_machines_and_jobs() {
    let l = Lab::new();
    l.worker();
    let machines = l.api("machines");
    let [helper, local] = &machines["machines"].as_array().unwrap()[..] else {
        panic!("{machines}")
    };
    for m in [helper, local] {
        assert_eq!(m["connection"]["state"], "connected", "{m}");
        assert_eq!(m["system"]["os"], std::env::consts::OS);
        assert!(m["cpu"]["cores"].as_u64() > Some(0));
        assert!(m["cpu"]["used_percent"].is_number());
        assert!(m["disk"]["available_bytes"].as_u64() > Some(0));
        assert!(m["memory"]["total_bytes"].as_u64() > Some(0));
    }
    assert_eq!(local["connection"]["type"], "local");
    assert_eq!(helper["connection"]["type"], "ssh");
    assert!(helper["connection"]["latency_ms"].is_number());
    assert_eq!(helper["tools"], serde_json::json!(["render"]));

    // One runs and uses something, and one waits for it.
    let busy = "touch \"$LAB/busy\"; while :; do :; done";
    let run = l.start(&["here", "-t", "4", "--", "sh", "-c", busy]);
    l.until(|| l.dir.join("busy").exists());
    let wait = l.start(&["here", "-t", "4", "-w", "second", "--", "true"]);
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 2);
    // A busy machine may give it no time at all in the moment it is read.
    let mut jobs = Value::Null;
    l.until(|| {
        jobs = l.api("jobs");
        jobs["jobs"][0]["used_cores"].as_f64() > Some(0.)
    });
    let [first, second] = &jobs["jobs"].as_array().unwrap()[..] else {
        panic!("{jobs}")
    };
    assert_eq!(
        (&first["state"], &first["machine"]),
        (&"running".into(), &"local".into())
    );
    assert!(first["memory_bytes"].as_u64() > Some(0));
    assert!(
        !jobs.to_string().contains("while"),
        "a command leaked: {jobs}"
    );
    assert_eq!(
        (&second["state"], &second["label"]),
        (&"waiting".into(), &"second".into())
    );
    assert_eq!(second["waiting_for"][0]["code"], "full", "{second}");
    assert_eq!(
        l.api("jobs?state=waiting")["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        l.api("jobs?machine=helper")["jobs"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let status = l.api("status");
    assert_eq!(status["summary"]["running"], 1);
    assert_eq!(status["machines"][1]["state"], "full");
    drop(run);
    assert_eq!(wait.code(), 0);
    assert_eq!(l.api("history")["runs"][0]["outcome"], "passed");
    assert_eq!(
        l.api("history?limit=1")["runs"].as_array().unwrap().len(),
        1
    );
    assert_eq!(l.api("history?project=other")["total"], 0);
    let usage = l.api("usage");
    assert_eq!(usage["by_hour"][0]["machine"], "local");
    // The older command says the system, too.
    assert_eq!(
        l.json(&["status"])["machines"][0]["os"],
        std::env::consts::OS
    );
    assert!(l.ok(&["status"]).contains(std::env::consts::OS));
}
#[test]
fn api_gives_what_people_call_a_machine() {
    let l = Lab::new();
    let file = l.dir.join("state/machines.toml");
    let plain = fs::read_to_string(&file).unwrap();
    let m = &l.api("machines")["machines"][0];
    assert!(m["label"].is_null() && m["description"].is_null(), "{m}");
    fs::write(
        &file,
        format!("{plain}label = 'Büro'\ndescription = 'Under the desk'\n"),
    )
    .unwrap();
    let m = &l.api("status")["machines"][0];
    assert_eq!(
        (&m["name"], &m["label"], &m["description"]),
        (&"local".into(), &"Büro".into(), &"Under the desk".into())
    );
    for wrong in ["label = ' '", "description = \"two\\nlines\""] {
        fs::write(&file, format!("{plain}{wrong}\n")).unwrap();
        let o = l.cmd(&["status"]).output().unwrap();
        assert!(!o.status.success());
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(said.contains("is one line of text"), "{said}");
    }
}
#[test]
fn api_says_why_a_machine_takes_nothing() {
    let l = Lab::new();
    l.worker();
    fs::write(l.dir.join("offline"), "").unwrap();
    l.ok(&["mine", "local", "--in", "10m"]);
    l.ok(&["avoid", "local", "--why", "release"]);
    let s = l.api("status");
    let helper = &s["machines"][0];
    assert_eq!(helper["state"], "offline");
    assert_eq!(helper["connection"]["problem"]["code"], "ssh");
    assert!(helper["connection"]["problem"]["fix"].is_string());
    assert!(helper["cpu"]["used_cores"].is_null());
    assert_eq!(helper["system"]["os"], std::env::consts::OS);
    let local = &s["machines"][1];
    assert_eq!(local["blocked"]["code"], "reserved");
    assert!(local["queue"]["reserved"]["stops_jobs_at"].is_string());
    assert_eq!(s["avoiding"][0]["why"], "release");
    for (path, code) in [
        ("machines/none", "not_found"),
        ("nothing", "not_found"),
        ("history?hours=-1", "bad_parameter"),
        ("history?project=%zz", "bad_parameter"),
        ("status?x=1", "bad_parameter"),
        ("jobs?state=odd", "bad_parameter"),
        ("samples", "needs_server"),
        ("events", "needs_server"),
    ] {
        let o = l.cmd(&["api", path]).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{path}");
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["error"]["code"], code, "{path}");
    }
    let index: Value = serde_json::from_str(&l.ok(&["api"])).unwrap();
    let all: Value = serde_json::from_str(&l.ok(&["api", "openapi.json"])).unwrap();
    for e in index["endpoints"].as_array().unwrap() {
        let path = e["path"].as_str().unwrap();
        assert!(
            path.ends_with("openapi.json") || all["paths"][path].is_object(),
            "{path}"
        );
        let described = all["paths"][path]["get"]["parameters"].as_array();
        let query = described
            .into_iter()
            .flatten()
            .filter(|p| p["in"] == "query");
        assert_eq!(
            query.count(),
            e["parameters"].as_array().unwrap().len(),
            "{path}"
        );
    }
}
#[test]
fn the_server_gives_the_same_and_only_reads() {
    let l = Lab::new();
    l.worker();
    let s = Server::new(&l, &[]);
    // Nobody has asked yet, so no machine was contacted.
    thread::sleep(Duration::from_millis(500));
    assert!(!l.dir.join("transport").exists());
    // The first request waits for a machine, but not for one that takes long.
    l.until(|| s.get("status")["summary"]["connected"] == 2);
    for path in [
        "machines",
        "machines/helper",
        "jobs",
        "history",
        "usage",
        "samples",
    ] {
        s.get(path);
    }
    // Many readers cost the machine one session.
    let sessions = || {
        let log = fs::read_to_string(l.dir.join("transport")).unwrap();
        log.lines().filter(|l| l.contains("__vitals")).count()
    };
    l.until(|| {
        s.get("samples")["machines"]["helper"]
            .as_array()
            .unwrap()
            .len()
            >= 2
    });
    assert_eq!(sessions(), 1);
    let (code, head, body) = s.ask("/metrics", "Host: localhost\r\n");
    assert_eq!(code, 200);
    assert!(head.contains("text/plain"));
    assert!(
        body.contains("cfleet_machine_connected{machine=\"helper\"} 1\n"),
        "{body}"
    );
    assert!(!body.contains("null") && body.contains("# TYPE cfleet_cpu_used_cores gauge\n"));

    let code = |r: &str| s.raw(r).0;
    assert_eq!(
        code("POST /api/v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        405
    );
    assert_eq!(
        code("GET /api/v1/status HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
        403
    );
    assert_eq!(code("GET /api/v1/status HTTP/1.1\r\n\r\n"), 403);
    assert_eq!(
        code("GET /healthz HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
        200
    );
    assert_eq!(
        code("GET /machines.toml HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        404
    );
    assert_eq!(
        code("GET /api/v1/../../machines.toml HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        404
    );
    assert_eq!(
        code("GET /api/v1/samples?machine=x HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        404
    );
    assert_eq!(code("nonsense\r\n\r\n"), 400);
    assert_eq!(
        code("GET /api/v1/status HTTP/1.1\r\nHost: localhost\r\nHost: a\r\n\r\n"),
        400
    );
    let (n, head, body) =
        s.raw("HEAD /api/v1 HTTP/1.1\r\nHost: localhost\r\nOrigin: https://a.example\r\n\r\n");
    assert_eq!((n, body.as_str()), (200, ""));
    assert!(!head.contains("Access-Control"));

    // A list that doesn't load changes nothing, and says so.
    let list = l.dir.join("state/machines.toml");
    let good = fs::read_to_string(&list).unwrap();
    fs::write(&list, "local = ").unwrap();
    l.until(|| s.get("status")["warnings"].as_array().unwrap().len() == 1);
    assert_eq!(s.get("status")["summary"]["machines"], 2);
    fs::write(&list, good.replace("order=-1", "enabled=false")).unwrap();
    l.until(|| s.get("machines/helper")["state"] == "disabled");

    unsafe { libc::kill(s.process.0.id() as i32, libc::SIGTERM) };
    assert_eq!(s.process.code(), 0);
}
#[test]
fn a_token_guards_what_others_can_reach() {
    let l = Lab::new();
    let s = Server::new(
        &l,
        &[
            "--listen",
            "0.0.0.0:0",
            "--allow-origin",
            "https://dash.example",
        ],
    );
    let file = PathBuf::from(s.info["token_file"].as_str().unwrap());
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let token = fs::read_to_string(&file).unwrap();
    let token = token.trim();
    assert_eq!(token.len(), 64);
    let ask = |h: &str| s.ask("/api/v1", h);
    assert_eq!(ask("Host: localhost\r\n").0, 401);
    assert_eq!(
        ask("Host: localhost\r\nAuthorization: Bearer wrong\r\n").0,
        401
    );
    assert_eq!(s.ask("/metrics", "Host: localhost\r\n").0, 401);
    assert_eq!(s.ask("/api/v1/events", "Host: localhost\r\n").0, 401);
    // Whoever has it may use any name.
    let good = format!("Host: box.example\r\nAuthorization: Bearer {token}\r\n");
    assert_eq!(ask(&good).0, 200);
    let from = |o: &str| ask(&format!("{good}Origin: {o}\r\n")).1;
    assert!(
        from("https://dash.example")
            .contains("Access-Control-Allow-Origin: https://dash.example\r\n")
    );
    assert!(!from("https://other.example").contains("Access-Control-Allow"));
    let (code, head, _) =
        s.raw("OPTIONS /api/v1 HTTP/1.1\r\nHost: a\r\nOrigin: https://dash.example\r\n\r\n");
    assert_eq!(code, 204);
    assert!(head.contains("Allow-Headers: Authorization"));
    // The next start uses the same one.
    let again = Server::new(&l, &["--token-file", file.to_str().unwrap()]);
    assert_eq!(again.ask("/api/v1", &good).0, 200);
    let short = l.dir.join("short");
    fs::write(&short, "secret").unwrap();
    assert!(
        !l.cmd(&["serve", "--token-file", short.to_str().unwrap()])
            .output()
            .unwrap()
            .status
            .success()
    );
}
#[test]
fn events_tell_what_changes() {
    use std::io::BufRead;
    let l = Lab::new();
    let s = Server::new(&l, &[]);
    let stream = s.open("GET /api/v1/events HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut lines = std::io::BufReader::new(stream).lines().map(|l| l.unwrap());
    let mut next = |want: &str| -> Value {
        loop {
            let line = lines.next().unwrap();
            if let Some(kind) = line.strip_prefix("event: ") {
                let data = lines.next().unwrap();
                if kind == want {
                    return serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
                }
            }
        }
    };
    let status = next("status");
    described(&status, "status");
    assert_eq!(status["jobs"].as_array().unwrap().len(), 0);
    let job = l.start(&["here", "-w", "seen", "--", "sleep", "2.5"]);
    let running = loop {
        let s = next("status");
        if s["jobs"][0]["state"] == "running" {
            break s;
        }
    };
    assert_eq!(running["jobs"][0]["label"], "seen");
    assert_eq!(job.code(), 0);
    let ended = next("job_ended");
    assert_eq!(
        (&ended["label"], &ended["outcome"]),
        (&"seen".into(), &"passed".into())
    );
    let all: Value = serde_json::from_str(include_str!("../src/openapi.json")).unwrap();
    matches_schema(
        &all,
        &all["components"]["schemas"]["Run"],
        &ended,
        "job_ended",
    );
}
#[test]
fn a_machine_that_leaves_is_noticed_and_comes_back() {
    let l = Lab::new();
    l.worker();
    let s = Server::new(&l, &[]);
    l.until(|| s.get("machines/helper")["connection"]["state"] == "connected");
    fs::write(l.dir.join("offline"), "").unwrap();
    // The open session outlives the stand-in's outage, so end it as well.
    let session = fs::read_to_string(l.dir.join("session")).unwrap();
    unsafe { libc::kill(session.trim().parse().unwrap(), libc::SIGKILL) };
    l.until(|| s.get("machines/helper")["state"] == "offline");
    let m = s.get("machines/helper");
    assert!(m["cpu"]["used_cores"].is_null() && m["cpu"]["cores"].is_number());
    assert!(m["connection"]["last_seen_at"].is_string());
    assert!(m["connection"]["next_check_at"].as_str() > m["connection"]["checked_at"].as_str());
}

#[test]
fn lanes_in_a_folder_of_choice() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    let base = fs::read_to_string(&cfg).unwrap();
    let machine = |extra: &str| fs::write(&cfg, format!("{base}{extra}")).unwrap();
    machine("mirrors = '../out'\n");
    assert!(!l.cmd(&["status"]).output().unwrap().status.success());
    machine("mirrors = 'dev/mirrors'\n");
    // A folder from before is taken over: its build stays, its old source goes.
    let lane = l.dir.join("user/dev/mirrors/work-app");
    fs::create_dir_all(lane.join("build")).unwrap();
    fs::write(lane.join("build/kept"), "warm").unwrap();
    fs::write(lane.join("stale"), "old").unwrap();
    fs::write(l.project.join("source"), "new").unwrap();
    l.ok(&[
        "run",
        "app",
        "cat build/kept source && test ! -e stale && echo app > build/app",
    ]);
    assert_eq!(fs::read_to_string(lane.join("build/app")).unwrap(), "app\n");
    assert_eq!(l.ok(&["run", "app", "--quick", "cat build/app"]), "app\n");
    // The lane that made room is one cfleet made, and only that.
    let mine = lane.with_file_name("not-a-lane");
    fs::create_dir(&mine).unwrap();
    machine("mirrors = 'dev/mirrors'\nlimits={min_disk_gb=4000000000}\n");
    let job = l.start(&["run", "other", "true"]);
    l.until(|| !lane.exists());
    assert!(mine.exists());
    unsafe {
        libc::kill(job.0.id() as i32, libc::SIGTERM);
    }
    assert_eq!(job.code(), 143);
}

#[test]
fn a_folder_that_took_a_lanes_place_is_not_cleaned_up() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    let base = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, format!("{base}mirrors = 'lanes'\n")).unwrap();
    let lanes = l.dir.join("user/lanes");
    fs::create_dir_all(lanes.join("before")).unwrap();
    fs::write(lanes.join("before/mine"), "x").unwrap();
    for lane in ["moved", "gone", "old", "cold"] {
        l.ok(&["run", lane, "true"]);
    }
    let at = |lane: &str| lanes.join(format!("work-{lane}"));
    let mine = |lane: &str| {
        fs::create_dir(at(lane)).unwrap();
        fs::write(at(lane).join("mine"), "x").unwrap();
    };
    fs::rename(at("moved"), lanes.join("elsewhere")).unwrap();
    mine("moved");
    fs::remove_dir_all(at("gone")).unwrap();
    mine("gone");
    // Marks of 0.5 and before say only where the lane was. Here one of your
    // own folders took its place that is older than the lane.
    for mark in fs::read_dir(l.dir.join("state/usage")).unwrap() {
        let mark = mark.unwrap().path();
        let place = fs::read_to_string(&mark).unwrap();
        let (place, _) = place.split_once('\n').unwrap();
        if at("old") == *place {
            let then = mark.metadata().unwrap().modified().unwrap();
            fs::write(&mark, place).unwrap();
            fs::File::open(&mark).unwrap().set_modified(then).unwrap();
        }
    }
    fs::remove_dir_all(at("old")).unwrap();
    fs::rename(lanes.join("before"), at("old")).unwrap();
    fs::write(
        &cfg,
        format!("{base}mirrors = 'lanes'\nlimits={{min_disk_gb=4000000000}}\n"),
    )
    .unwrap();
    let job = l.start(&["run", "other", "true"]);
    l.until(|| !at("cold").exists());
    for lane in ["moved", "gone", "old"] {
        assert!(at(lane).join("mine").exists(), "{lane}");
    }
    unsafe {
        libc::kill(job.0.id() as i32, libc::SIGTERM);
    }
    assert_eq!(job.code(), 143);
}
#[test]
fn results_go_to_the_checkout_that_asked() {
    let l = Lab::new();
    l.worker();
    let other = l.dir.join("other");
    fs::create_dir_all(other.join("out/lane")).unwrap();
    fs::copy(l.project.join("cfleet.toml"), other.join("cfleet.toml")).unwrap();
    fs::write(other.join("out/lane/data"), "theirs").unwrap();
    fs::write(l.dir.join("block-fetch"), "").unwrap();
    assert_eq!(
        l.start(&["run", "lane", "echo ours > out/data"]).code(),
        252
    );
    fs::remove_file(l.dir.join("block-fetch")).unwrap();
    let there = |from: &Path| {
        l.cmd(&["fetch", "lane"])
            .current_dir(from)
            .output()
            .unwrap()
    };
    let o = there(&other);
    assert!(!o.status.success());
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(said.contains(l.project.to_str().unwrap()), "{said}");
    assert_eq!(
        fs::read_to_string(other.join("out/lane/data")).unwrap(),
        "theirs"
    );
    // A checkout that is gone, such as a worktree, can't ask for them any more.
    let moved = l.dir.join("moved");
    fs::rename(&l.project, &moved).unwrap();
    success(there(&moved));
    assert_eq!(
        fs::read_to_string(moved.join("out/lane/data")).unwrap(),
        "ours\n"
    );
}
#[test]
fn a_stage_may_be_edited_wherever_it_is() {
    let l = Lab::new();
    fs::write(l.project.join("source"), "original").unwrap();
    let stage = l.dir.join("state/look");
    l.ok(&["stage", "code", stage.to_str().unwrap()]);
    fs::write(stage.join("source"), "edited").unwrap();
    l.ok(&["run", "code", "grep original source"]);
}
#[test]
fn a_lane_waits_for_a_direct_job_in_its_folder() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    let base = fs::read_to_string(&cfg).unwrap();
    for (more, folder) in [("mirrors = 'lanes'\n", "lanes"), ("", "state/mirrors")] {
        fs::write(&cfg, format!("{base}{more}")).unwrap();
        l.ok(&["run", "a", "true"]);
        let lanes = if more.is_empty() {
            l.dir.join(folder)
        } else {
            l.dir.join("user").join(folder)
        };
        let lane = fs::read_dir(lanes).unwrap().next().unwrap().unwrap().path();
        let go = l.dir.join("go");
        let direct = l.start(&[
            "queue",
            "local",
            "--no-gpu",
            "-t",
            "1",
            "--dir",
            lane.to_str().unwrap(),
            "--",
            "echo x > input; touch $LAB/started; until test -e $LAB/go; do sleep .05; done; cat input",
        ]);
        l.until(|| l.dir.join("started").exists());
        let run = l.start(&["run", "a", "-t", "1", "touch $LAB/ran"]);
        thread::sleep(Duration::from_millis(700));
        assert!(!l.dir.join("ran").exists(), "{folder}");
        fs::write(&go, "").unwrap();
        assert_eq!((direct.code(), run.code()), (0, 0), "{folder}");
        for name in ["go", "started", "ran"] {
            fs::remove_file(l.dir.join(name)).unwrap();
        }
    }
}

/// As `l`, with the end of failed jobs' output kept.
fn keeping(l: &Lab, kb: u32) {
    let p = l.dir.join("state/machines.toml");
    let cfg = fs::read_to_string(&p).unwrap();
    fs::write(p, format!("failed_output_kb = {kb}\n{cfg}")).unwrap();
}
#[test]
fn the_end_of_a_failed_jobs_output_is_kept_if_asked() {
    let l = Lab::new();
    l.worker();
    let fail = "echo early; seq 1000; echo last words >&2; exit 3";
    let kept = l.dir.join("state/failed");
    assert_eq!(
        l.cmd(&["run", "one", fail]).status().unwrap().code(),
        Some(3)
    );
    assert!(!kept.exists());
    let o = l.cmd(&["failed"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("failed_output_kb = 16"));

    keeping(&l, 1);
    for on in ["local", "helper"] {
        let o = l.cmd(&["run", on, "--on", on, fail]).output().unwrap();
        assert_eq!(o.status.code(), Some(3));
        // All of it still arrives, each stream on its own.
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(out.starts_with("early\n1\n") && out.ends_with("\n1000\n"));
        assert!(String::from_utf8_lossy(&o.stderr).contains("last words"));
    }
    let code = |a: &[&str]| l.cmd(a).output().unwrap().status.code();
    assert_eq!(
        code(&["here", "--", "sh", "-c", "echo from here; exit 4"]),
        Some(4)
    );
    assert_eq!(code(&["run", "fine", "echo fine"]), Some(0));
    assert_eq!(
        code(&["run", "look", "--quick", "echo no; exit 5"]),
        Some(5)
    );

    let all = l.json(&["failed"]);
    let rows = all["failed"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{all}");
    for (row, on) in rows.iter().zip(["local", "helper"]) {
        assert_eq!(
            (&row["machine"], &row["how"], &row["code"]),
            (&on.into(), &"failed".into(), &3.into())
        );
        let output = row["output"].as_str().unwrap();
        assert!(output.len() <= 1024 && output.contains("last words"));
        assert!(output.contains("\n1000\n") && !output.contains("early"));
    }
    assert_eq!(rows[2]["output"], "from here\n");
    let id = rows[2]["id"].as_str().unwrap();
    assert_eq!(l.ok(&["failed", id]), "from here\n");
    assert!(l.ok(&["failed"]).contains(id));
    assert!(!l.cmd(&["failed", "other"]).status().unwrap().success());
    for file in fs::read_dir(&kept).unwrap() {
        let mode = file.unwrap().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Only the newest stay, and none for more than two weeks.
    let old = kept.join("old");
    fs::write(&old, "x").unwrap();
    fs::File::open(&old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(15 * 86400))
        .unwrap();
    for n in 0..205 {
        fs::write(kept.join(format!("more-{n}")), "x").unwrap();
    }
    assert_eq!(code(&["run", "again", fail]), Some(3));
    assert!(!old.exists());
    assert_eq!(fs::read_dir(&kept).unwrap().count(), 200);
}
#[test]
fn a_job_cannot_tell_that_its_output_is_kept() {
    let l = Lab::new();
    keeping(&l, 16);
    let sh = |line: &str| {
        let mut full = Command::new("sh");
        full.args(["-c", line]).env_clear().current_dir(&l.project);
        for (k, v) in l.cmd(&[]).get_envs() {
            full.env(k, v.unwrap());
        }
        success(full.output().unwrap())
    };
    // Both streams into one place: their lines keep their order.
    let mixed = "for n in 1 2 3 4 5 6 7 8 9; do echo $n; echo $n >&2; done";
    let wanted = (1..10).map(|n| format!("{n}\n{n}\n")).collect::<String>();
    assert_eq!(sh(&format!("'{BIN}' here -- sh -c '{mixed}' 2>&1")), wanted);
    sh(&format!("'{BIN}' here -- sh -c '{mixed}' >>log 2>&1"));
    assert_eq!(fs::read_to_string(l.project.join("log")).unwrap(), wanted);
    // A file that isn't appended to is one a program may seek in.
    sh(&format!(
        "'{BIN}' here -- sh -c 'test -f /dev/stdout || test -f /dev/fd/1' >plain"
    ));
    // A reader that leaves ends a program that writes on and on.
    let begun = Instant::now();
    assert_eq!(
        sh(&format!("'{BIN}' here -- yes 2>/dev/null | head -1")),
        "y\n"
    );
    // What a job leaves behind doesn't hold up its end.
    sh(&format!(
        "'{BIN}' here -- sh -c 'sleep 60 & echo done; exit 3' || test $? = 3"
    ));
    assert!(begun.elapsed() < Duration::from_secs(20));
}

fn lives(pid: &str) -> bool {
    let pid = pid.trim().parse().unwrap();
    assert!(pid > 1);
    unsafe { libc::kill(pid, 0) == 0 }
}
/// Starts `sleep` in a session of its own, and writes down its process.
const APART: &str = r#"apart() { perl -MPOSIX -e 'POSIX::setsid(); open F, ">$ENV{LAB}/$ARGV[0].new"; print F $$; close F; rename "$ENV{LAB}/$ARGV[0].new", "$ENV{LAB}/$ARGV[0]"; close STDOUT; close STDERR; exec "sleep", "90"' $1; }
"#;
#[test]
fn a_slow_answer_from_the_system_delays_no_stop() {
    let l = Lab::new();
    let cfg = l.dir.join("state/machines.toml");
    let text = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, text + "[machine.local.limits]\nmin_disk_gb = 1\n").unwrap();
    let df = l.dir.join("bin/df");
    fs::write(
        &df,
        "#!/bin/sh
if test -e $LAB/running; then touch $LAB/asked; exec sleep 30; fi
echo Filesystem; echo 'fixture 99999999 1 99999998 1% /'\n",
    )
    .unwrap();
    fs::set_permissions(&df, fs::Permissions::from_mode(0o700)).unwrap();
    let job = l.start(&["run", "a", "touch $LAB/running; sleep 40"]);
    l.until(|| l.dir.join("asked").exists());
    unsafe { libc::kill(job.0.id() as i32, libc::SIGTERM) };
    let start = Instant::now();
    assert_eq!(job.code(), 143);
    assert!(start.elapsed() < Duration::from_secs(8));
}
#[test]
fn nothing_outlives_a_killed_worker() {
    let l = Lab::new();
    // The second has lost its parents. Only its environment tells whose it is,
    // and macOS doesn't show that of its own programs.
    let job = l.start(&[
        "run",
        "a",
        &format!(
            "{APART}apart child & (apart orphan &)
until test -s $LAB/child && test -s $LAB/orphan; do sleep .05; done
echo $PPID > $LAB/worker; touch $LAB/running; sleep 40"
        ),
    ]);
    l.until(|| l.dir.join("running").exists());
    let pid = |name: &str| fs::read_to_string(l.dir.join(name)).unwrap();
    let (child, orphan) = (pid("child"), pid("orphan"));
    assert!(lives(&child) && lives(&orphan));
    unsafe { libc::kill(pid("worker").trim().parse().unwrap(), libc::SIGKILL) };
    l.until(|| !lives(&child));
    if cfg!(target_os = "linux") {
        l.until(|| !lives(&orphan));
    } else {
        unsafe { libc::kill(orphan.trim().parse().unwrap(), libc::SIGKILL) };
    }
    drop(job);
}
#[test]
fn a_server_may_stay_after_its_job_but_not_after_a_stop() {
    let l = Lab::new();
    let server = |then: &str| {
        // With a shell between them that is still there when the job ends.
        format!(
            "{APART}({{ apart server; true; }} &); until test -s $LAB/server; do sleep .05; done; {then}"
        )
    };
    l.ok(&["run", "a", &server("true")]);
    let pid = fs::read_to_string(l.dir.join("server")).unwrap();
    assert!(lives(&pid));
    unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    if cfg!(target_os = "linux") {
        fs::remove_file(l.dir.join("server")).unwrap();
        let job = l.start(&["run", "a", &server("touch $LAB/running; sleep 40")]);
        l.until(|| l.dir.join("running").exists());
        let pid = fs::read_to_string(l.dir.join("server")).unwrap();
        assert!(lives(&pid));
        unsafe { libc::kill(job.0.id() as i32, libc::SIGTERM) };
        assert_eq!(job.code(), 143);
        l.until(|| !lives(&pid));
    }
}
#[test]
fn a_job_is_not_charged_for_cfleets_own_questions() {
    let l = Lab::new();
    // Asked about once a second while the job sleeps.
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nplaying='i=0; while test $i -lt 60000; do i=$((i+1)); done; false'\n",
    )
    .unwrap();
    l.ok(&["run", "a", "sleep 3"]);
    let log = fs::read_to_string(l.dir.join("state/jobs.jsonl")).unwrap();
    let job: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    let used = job["cpu_ms"].as_u64().unwrap();
    assert!(used < 60, "{used} ms of CPU time for a sleep");
}
#[test]
fn a_removed_output_folder_keeps_the_exit_code() {
    let l = Lab::new();
    assert_eq!(l.start(&["run", "a", "rm -rf out; exit 42"]).code(), 42);
    assert_eq!(
        fs::read_dir(l.dir.join("state/pending")).unwrap().count(),
        0
    );
    l.ok(&["run", "a", "rm -rf out"]);
}
#[test]
fn a_job_that_has_not_begun_returns_nothing() {
    let l = Lab::new();
    l.ok(&["run", "a", "echo old > out/data"]);
    fs::remove_dir_all(l.project.join("out")).unwrap();
    let file = l.dir.join("activity");
    fs::write(&file, "game").unwrap();
    let cfg = l.dir.join("state/machines.toml");
    let text = fs::read_to_string(&cfg).unwrap();
    fs::write(
        &cfg,
        format!("{text}[machine.local.limits]\nactivity_file = {file:?}\n"),
    )
    .unwrap();
    let job = l.start(&["run", "a", "--fetch", "all", "true"]);
    let state = || fs::read_to_string(l.dir.join("state/state.json")).unwrap();
    l.until(|| {
        let state: Value = serde_json::from_str(&state()).unwrap();
        state["jobs"][0]["idle"].as_u64() > Some(0)
    });
    assert!(!l.project.join("out/a/data").exists());
    drop(job);
}
#[test]
fn results_outlive_the_process_that_waited_for_them() {
    let l = Lab::new();
    l.worker();
    let fetch = || l.cmd(&["fetch", "a"]).output().unwrap();
    let said = |o: &Output| String::from_utf8_lossy(&o.stderr).into_owned();
    // While it waits, nobody else may take them.
    let job = l.start(&["run", "a", "touch $LAB/running; sleep 40"]);
    l.until(|| l.dir.join("running").exists());
    let o = fetch();
    assert!(!o.status.success() && said(&o).contains("still running"));
    unsafe { libc::kill(job.0.id() as i32, libc::SIGTERM) };
    assert_eq!(job.code(), 143);
    // Killed just as the command ends. Should the worker see it first, the
    // command counts as stopped and there is nothing to fetch: try again.
    let fetched = (0..5).any(|_| {
        let mut job = l.start(&[
            "run",
            "a",
            "echo done > out/data; until test -s $LAB/caller; do sleep .05; done; kill -9 $(cat $LAB/caller)",
        ]);
        fs::write(l.dir.join("caller"), job.0.id().to_string()).unwrap();
        assert!(!job.0.wait().unwrap().success());
        fs::remove_file(l.dir.join("caller")).unwrap();
        let mut o = fetch();
        l.until(|| {
            o.status.success() || {
                o = fetch();
                false
            }
        });
        String::from_utf8_lossy(&o.stdout).contains("passed")
    });
    assert!(fetched);
    let data = l.project.join("out/a/data");
    assert_eq!(fs::read_to_string(data).unwrap(), "done\n");
}
#[test]
fn late_results_do_not_replace_those_of_a_later_job() {
    let l = Lab::new();
    l.worker();
    let block = l.dir.join("block-fetch");
    fs::write(&block, "").unwrap();
    let old = "echo old | tee out/data out/log";
    assert_eq!(l.start(&["run", "a", old]).code(), 252);
    fs::remove_file(&block).unwrap();
    l.ok(&["run", "a", "echo new > out/data"]);
    l.ok(&["fetch", "a"]);
    let read = |name| fs::read_to_string(l.project.join("out/a").join(name)).unwrap();
    assert_eq!((&*read("data"), &*read("log")), ("new\n", "old\n"));
}
#[test]
fn an_exclusive_job_waits_for_a_look_and_then_goes_first() {
    let l = Lab::new();
    let look = |name: &str| {
        let text = format!("touch $LAB/{name}; until test -e $LAB/done; do sleep .05; done");
        l.start(&["here", "--quick", "--", "sh", "-c", &text])
    };
    let there = |name: &str| l.dir.join(name).exists();
    let first = look("first");
    l.until(|| there("first"));
    let alone = l.start(&[
        "here",
        "--alone",
        "--",
        "sh",
        "-c",
        "test ! -e $LAB/second; touch $LAB/alone; sleep 1; test ! -e $LAB/second",
    ]);
    l.until(|| l.json(&["status"])["machines"][0]["waiting"] == 1);
    let second = look("second");
    thread::sleep(Duration::from_millis(900));
    assert!(!there("alone") && !there("second"));
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!([first.code(), alone.code(), second.code()], [0, 0, 0]);
}
#[test]
fn a_waiting_job_does_not_go_to_a_machine_disabled_meanwhile() {
    let l = Lab::new();
    l.worker();
    let on = ["--on", "helper", "--why", "test", "-t", "3"];
    let run = |lane: &str, command: &str| {
        let mut args = vec!["run", lane];
        args.extend(on);
        args.push(command);
        l.start(&args)
    };
    let first = run(
        "a",
        "touch $LAB/first; until test -e $LAB/done; do sleep .05; done",
    );
    l.until(|| l.dir.join("first").exists());
    let second = run("b", "touch $LAB/second");
    l.until(|| l.json(&["status"])["jobs"].as_array().unwrap().len() == 2);
    let p = l.dir.join("state/machines.toml");
    let cfg = fs::read_to_string(&p).unwrap();
    fs::write(
        &p,
        cfg.replace("ssh='fixture'", "ssh='fixture'\nenabled=false"),
    )
    .unwrap();
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(first.code(), 0);
    thread::sleep(Duration::from_millis(2500));
    assert!(!l.dir.join("second").exists());
    fs::write(&p, cfg).unwrap();
    assert_eq!(second.code(), 0);
}
#[test]
fn nested_runs_that_would_wait_for_each_other_are_told() {
    let l = Lab::new();
    let run = |own: &str, other: &str| {
        let text = format!(
            "touch $LAB/{own}; until test -e $LAB/{other}; do sleep .05; done
\"$TOOL\" run {other} -t 1 true 2> $LAB/{own}.said"
        );
        Running(
            l.cmd(&["run", own, "-t", "2", &text])
                .env("TOOL", BIN)
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let (a, b) = (run("a", "b"), run("b", "a"));
    let mut codes = [a.code(), b.code()];
    codes.sort_unstable();
    assert_eq!(codes, [0, 1]);
    let said = |n: &str| fs::read_to_string(l.dir.join(n)).unwrap();
    assert!((said("a.said") + &said("b.said")).contains("forever"));
    // Nobody waits for them any more.
    l.ok(&["run", "a", "true"]);
}
#[test]
fn queue_keeps_the_arguments_apart() {
    let l = Lab::new();
    let words = ["printf", "%s|", "a  b", "$HOME", "it's", "{threads}"];
    let mut args = vec!["queue", "local", "--no-gpu", "-t", "1", "--"];
    args.extend(words);
    assert_eq!(l.ok(&args), "a  b|$HOME|it's|1|");
}

#[test]
fn results_that_cannot_all_be_collected_replace_nothing() {
    let l = Lab::new();
    l.ok(&["run", "a", "echo old > out/data"]);
    let job = l.start(&[
        "run",
        "a",
        "echo new > out/data; echo x > out/locked; chmod 0 out/locked",
    ]);
    assert_eq!(job.code(), 252);
    let data = || fs::read_to_string(l.project.join("out/a/data")).unwrap();
    assert_eq!(data(), "old\n");
    l.ok(&["run", "a", "--fetch", "all", "chmod 600 out/locked"]);
    assert_eq!(data(), "new\n");
}
#[test]
fn a_checkout_that_took_anothers_place_gets_none_of_its_results() {
    let l = Lab::new();
    let job = l.start(&[
        "run",
        "a",
        "echo theirs > out/data; touch $LAB/running; until test -e $LAB/done; do sleep .05; done",
    ]);
    l.until(|| l.dir.join("running").exists());
    let moved = l.dir.join("moved");
    fs::rename(&l.project, &moved).unwrap();
    fs::create_dir_all(l.project.join("out/a")).unwrap();
    fs::copy(moved.join("cfleet.toml"), l.project.join("cfleet.toml")).unwrap();
    let mine = l.project.join("out/a/data");
    fs::write(&mine, "mine").unwrap();
    fs::File::open(&mine)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(job.code(), 252);
    assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
    success(l.cmd(&["fetch", "a"]).current_dir(&moved).output().unwrap());
    let theirs = fs::read_to_string(moved.join("out/a/data")).unwrap();
    assert_eq!(theirs, "theirs\n");
    // Also if that happens while it waits for another job's results.
    fs::remove_dir_all(&l.project).unwrap();
    fs::rename(&moved, &l.project).unwrap();
    l.ok(&["run", "a", "echo first > out/data"]);
    let returned = l.dir.join("state/returned");
    let locks: Vec<_> = fs::read_dir(returned)
        .unwrap()
        .map(|e| fs::File::open(e.unwrap().path().join("mutex")).unwrap())
        .collect();
    for lock in &locks {
        lock.lock().unwrap()
    }
    let job = l.start(&["run", "a", "echo second > out/data; touch $LAB/ended"]);
    l.until(|| l.dir.join("ended").exists());
    thread::sleep(Duration::from_millis(1500));
    fs::rename(&l.project, &moved).unwrap();
    fs::create_dir_all(l.project.join("out/a")).unwrap();
    fs::write(&mine, "mine").unwrap();
    fs::File::open(&mine)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    drop(locks);
    assert_eq!(job.code(), 252);
    assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
}
#[test]
fn a_direct_job_cannot_wait_for_the_folder_it_has() {
    let l = Lab::new();
    l.ok(&["run", "a", "true"]);
    let lanes = l.dir.join("state/mirrors");
    let lane = fs::read_dir(lanes).unwrap().next().unwrap().unwrap().path();
    let job = Running(
        l.cmd(&[
            "queue",
            "local",
            "--no-gpu",
            "--dir",
            lane.to_str().unwrap(),
        ])
        .args(["--", "\"$TOOL\" run a true 2> $LAB/said"])
        .env("TOOL", BIN)
        .spawn()
        .unwrap(),
    );
    assert_eq!(job.code(), 1);
    let said = fs::read_to_string(l.dir.join("said")).unwrap();
    assert!(said.contains("active lane"), "{said}");
    // A look holds nothing, so nobody waits for it.
    let held = |quick: &[&str]| {
        let mut args = vec!["run", "a"];
        args.extend(quick);
        args.push("echo \"held $CFLEET_HELD\"");
        l.ok(&args)
    };
    assert!(held(&[]).contains("held :"));
    assert!(held(&["--quick"]).contains("held \n"));
    // The other way round, also through a job between them.
    let run = |command: &str| {
        let text = format!("{command} 2> $LAB/said");
        Running(
            l.cmd(&["run", "a", "-t", "1", &text])
                .env("TOOL", BIN)
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
        .code()
    };
    let queue = "\"$TOOL\" queue local --no-gpu -t 1 --dir . --";
    for command in [
        format!("{queue} true"),
        format!("\"$TOOL\" here -t 1 -- {queue} true"),
    ] {
        assert_ne!(run(&command), 0);
        let said = fs::read_to_string(l.dir.join("said")).unwrap();
        assert!(said.contains("forever"), "{said}");
    }
    // To look at the lane is no use of it.
    assert_eq!(run("\"$TOOL\" run a --quick true"), 0);
}
#[test]
fn cfleets_questions_end_with_the_job() {
    let l = Lab::new();
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nplaying='test -e $LAB/running || exit 1; echo $$ > $LAB/new; mv $LAB/new $LAB/rule; exec sleep 60'\n",
    )
    .unwrap();
    l.ok(&[
        "run",
        "a",
        "touch $LAB/running; until test -e $LAB/rule; do sleep .05; done",
    ]);
    let pid = fs::read_to_string(l.dir.join("rule")).unwrap();
    l.until(|| !lives(&pid));
    // Also what an answered one left running.
    fs::write(
        l.project.join("cfleet.toml"),
        "name='work'\nlinux='.'\nplaying='sleep 60 & echo $! > $LAB/left; exit 1'\n",
    )
    .unwrap();
    l.ok(&["run", "a", "true"]);
    let pid = fs::read_to_string(l.dir.join("left")).unwrap();
    l.until(|| !lives(&pid));
}
#[test]
fn an_unknown_disk_is_not_a_full_one() {
    let l = Lab::new();
    l.ok(&["run", "kept", "true"]);
    let lanes = || fs::read_dir(l.dir.join("state/mirrors")).unwrap().count();
    assert_eq!(lanes(), 1);
    let cfg = l.dir.join("state/machines.toml");
    let text = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, text + "[machine.local.limits]\nmin_disk_gb = 1\n").unwrap();
    let df = l.dir.join("bin/df");
    fs::write(&df, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&df, fs::Permissions::from_mode(0o700)).unwrap();
    let job = l.start(&["run", "other", "true"]);
    let state = || fs::read_to_string(l.dir.join("state/state.json")).unwrap();
    l.until(|| {
        let state: Value = serde_json::from_str(&state()).unwrap();
        state["jobs"][0]["idle"].as_u64() > Some(0)
    });
    assert_eq!(lanes(), 2);
    fs::remove_file(df).unwrap();
    assert_eq!(job.code(), 0);
}
#[test]
fn results_out_of_reach_keep_back_no_others() {
    let l = Lab::new();
    l.worker();
    let block = l.dir.join("block-fetch");
    fs::write(&block, "").unwrap();
    for name in ["one", "two"] {
        let text = format!("echo {name} > out/{name}");
        assert_eq!(l.start(&["run", "a", &text]).code(), 252);
    }
    fs::remove_file(block).unwrap();
    let mut pending: Vec<_> = fs::read_dir(l.dir.join("state/pending"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    pending.sort();
    let text = fs::read_to_string(&pending[0]).unwrap();
    fs::write(&pending[0], text.replace("\"helper\"", "\"removed\"")).unwrap();
    let o = l.cmd(&["fetch", "a"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no longer in machines.toml"));
    assert!(l.project.join("out/a/two").exists());
    assert!(pending[0].exists() && !pending[1].exists());
    // Nor does a damaged receipt.
    fs::write(&pending[0], "{").unwrap();
    fs::write(l.dir.join("block-fetch"), "").unwrap();
    assert_eq!(l.start(&["run", "a", "echo x > out/three"]).code(), 252);
    fs::remove_file(l.dir.join("block-fetch")).unwrap();
    l.ok(&["fetch", "a"]);
    assert!(l.project.join("out/a/three").exists());
}
#[test]
fn an_edit_keeps_the_whole_return_back() {
    let l = Lab::new();
    l.ok(&["run", "a", "echo old > out/a; echo old > out/b"]);
    let job = l.start(&[
        "run",
        "a",
        "echo new > out/a; echo new > out/b; touch $LAB/running; until test -e $LAB/done; do sleep .05; done",
    ]);
    l.until(|| l.dir.join("running").exists());
    fs::write(l.project.join("out/a/b"), "edited").unwrap();
    fs::write(l.dir.join("done"), "").unwrap();
    assert_eq!(job.code(), 252);
    let read = |n| fs::read_to_string(l.project.join("out/a").join(n)).unwrap();
    assert_eq!((&*read("a"), &*read("b")), ("old\n", "edited"));
    fs::remove_file(l.project.join("out/a/b")).unwrap();
    l.ok(&["fetch", "a"]);
    assert_eq!((&*read("a"), &*read("b")), ("new\n", "new\n"));
}
#[test]
#[cfg(target_os = "linux")]
fn a_stop_finds_the_children_of_what_it_finds() {
    let l = Lab::new();
    let job = l.start(&[
        "run",
        "a",
        "(setsid sh -c 'env -i sh -c \"echo \\$\\$ > $LAB/new; mv $LAB/new $LAB/child; exec sleep 90\"; true' &)
until test -s $LAB/child; do sleep .05; done; touch $LAB/running; sleep 40",
    ]);
    l.until(|| l.dir.join("running").exists());
    let pid = fs::read_to_string(l.dir.join("child")).unwrap();
    assert!(lives(&pid));
    unsafe { libc::kill(job.0.id() as i32, libc::SIGTERM) };
    assert_eq!(job.code(), 143);
    l.until(|| !lives(&pid));
}
#[test]
fn results_go_only_where_their_folder_was() {
    let l = Lab::new();
    let data = l.project.join("out/a/data");
    let returned = l.dir.join("state/returned");
    let hold = || {
        let locks: Vec<_> = fs::read_dir(&returned)
            .unwrap()
            .map(|e| fs::File::open(e.unwrap().path().join("mutex")).unwrap())
            .collect();
        for lock in &locks {
            lock.lock().unwrap()
        }
        locks
    };
    l.ok(&["run", "a", "echo first > out/data"]);
    // `out` becomes a link while the results wait for others to be written.
    let locks = hold();
    let job = l.start(&["run", "a", "echo second > out/data; touch $LAB/ended"]);
    l.until(|| l.dir.join("ended").exists());
    thread::sleep(Duration::from_millis(1500));
    let elsewhere = l.dir.join("elsewhere");
    fs::rename(l.project.join("out"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, l.project.join("out")).unwrap();
    drop(locks);
    assert_eq!(job.code(), 252);
    let kept = fs::read_to_string(elsewhere.join("a/data")).unwrap();
    assert_eq!(kept, "first\n");
    fs::remove_file(l.project.join("out")).unwrap();
    fs::rename(&elsewhere, l.project.join("out")).unwrap();
    // Another checkout takes the name while `fetch` waits.
    let locks = hold();
    let fetch = l.start(&["fetch", "a"]);
    thread::sleep(Duration::from_millis(1500));
    let moved = l.dir.join("moved");
    fs::rename(&l.project, &moved).unwrap();
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(&data, "mine").unwrap();
    fs::File::open(&data)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    drop(locks);
    assert_ne!(fetch.code(), 0);
    assert_eq!(fs::read_to_string(&data).unwrap(), "mine");
    success(l.cmd(&["fetch", "a"]).current_dir(&moved).output().unwrap());
    let theirs = fs::read_to_string(moved.join("out/a/data")).unwrap();
    assert_eq!(theirs, "second\n");
}
#[test]
fn results_that_are_hard_links_to_each_other_are_replaced() {
    let l = Lab::new();
    let job = [
        "run",
        "a",
        "for i in 1 2 3 4 5 6; do echo new > out/$i; done",
    ];
    l.ok(&job);
    let out = l.project.join("out/a");
    fs::write(out.join("1"), "old").unwrap();
    for i in 2..7 {
        fs::remove_file(out.join(i.to_string())).unwrap();
        fs::hard_link(out.join("1"), out.join(i.to_string())).unwrap();
    }
    l.ok(&job);
    for i in 1..7 {
        let file = out.join(i.to_string());
        assert_eq!(fs::read_to_string(file).unwrap(), "new\n");
    }
}
#[test]
fn a_direct_job_runs_in_the_folder_it_was_given() {
    let l = Lab::new();
    let (given, other) = (l.dir.join("given"), l.dir.join("other"));
    fs::create_dir(&given).unwrap();
    fs::create_dir(&other).unwrap();
    let link = l.dir.join("link");
    std::os::unix::fs::symlink(&given, &link).unwrap();
    l.ok(&["mine", "local"]);
    let job = l.start(&[
        "queue",
        "local",
        "--no-gpu",
        "--dir",
        link.to_str().unwrap(),
        "--",
        "touch here",
    ]);
    l.until(|| {
        let state = fs::read(l.dir.join("state/state.json")).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        state["jobs"].as_array().is_some_and(|j| !j.is_empty())
    });
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&other, &link).unwrap();
    l.ok(&["mine", "local", "--off"]);
    assert_eq!(job.code(), 0);
    assert!(given.join("here").exists());
    assert!(!other.join("here").exists());
}
