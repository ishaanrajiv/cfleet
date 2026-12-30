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
test "$1" = fixture || exit 97
shift
export HOME="$LAB/remote"
cd "$HOME"
echo "$*" >> "$LAB/transport"
test ! -f "$LAB/offline" || exit 255
case "$*" in
  *--sender*) test ! -f "$LAB/block-fetch" || exit 255;;
esac
exec sh -c "$*"
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let l = Self {
            _tmp: tmp,
            dir,
            project,
        };
        l.ok(&["init"]);
        l.ok(&["init", "--project"]);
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
                    "{}/bin:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin",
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
        serde_json::from_str(&self.ok(a)).unwrap()
    }
    fn worker(&self) {
        fs::write(self.project.join("cfleet.toml"), "name='work'\nlinux='.'\n").unwrap();
        let p = self.dir.join("state/machines.toml");
        let mut cfg = fs::read_to_string(&p).unwrap();
        cfg.push_str(&format!(
            "\n[machine.helper]\nssh='fixture'\nos='{}'\nthreads=3\nhas=['render']\norder=-1\n",
            std::env::consts::OS
        ));
        fs::write(p, cfg).unwrap();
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
                t.elapsed() < Duration::from_secs(12),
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
    assert!(
        !l.cmd(&["run", "test", "--on", "helper", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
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
fn mine_clears_free_and_stops_here() {
    let l = Lab::new();
    l.ok(&["free", "local"]);
    let j = l.start(&["here", "--", "sh", "-c", "touch running; exec sleep 30"]);
    l.until(|| l.project.join("running").exists());
    let m = l.json(&["mine", "local", "--in", "1s", "--json"]);
    assert_eq!(m["jobs"][0]["who"], "owner-id");
    assert_eq!(l.json(&["status", "--json"])["machines"][0]["free"], false);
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
    assert_eq!(l.json(&["ledger", "--ends"])["ends"]["not sent"], 1);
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
    let git = |args: &[&str]| {
        success(
            Command::new("git")
                .env_clear()
                .env("HOME", &l.dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&l.project)
                .output()
                .unwrap(),
        )
    };
    git(&["init", "-q"]);
    for n in ["committed", "working", "deleted", "extra"] {
        fs::write(l.project.join(n), "old").unwrap();
    }
    fs::write(
        l.project.join("cfleet.toml"),
        "name='demo'\n[lanes]\ntest=['working','deleted']\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "fixture"]);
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
    l.worker();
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
    if cfg!(target_os = "linux") {
        assert_eq!(placement("unknown"), "local");
    }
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
    fs::write(&cfg,format!("local='local'\n[machine.local]\nos='{}'\nthreads=4\nslots=1\nlimits={{cores=2.0,max_jobs=2}}\n",std::env::consts::OS)).unwrap();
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
    l.until(|| second_state.join("jobs.jsonl").exists());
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
    let cmd = "stat -c %Y data 2>/dev/null || stat -f %m data";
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
    let second = l.dir.join("other-binary");
    fs::copy(BIN, &second).unwrap();
    // A trailing byte gives this executable a different release identity.
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&second)
            .unwrap()
            .write_all(b"0")
            .unwrap();
        success(
            Command::new(&second)
                .args(["install", "--prefix", base])
                .output()
                .unwrap(),
        );
        assert_ne!(fs::read_link(&launcher).unwrap(), build);
        l.ok(&["install", "--prefix", base, "--back"]);
        assert_eq!(fs::read_link(&launcher).unwrap(), build);
    }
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
