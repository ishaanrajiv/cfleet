# V1 verification

V1 targets Linux and macOS with one-shot SSH workers. The host suite is the development gate. Native release qualification, public distribution and migration each require separate decisions.

## Reproduce on one host

Run `scripts/test` from this repository. It needs stable Rust with rustfmt and Clippy, Git, tar, rsync 3 and a SHA-256 utility. Cargo can use cached crates with `CARGO_NET_OFFLINE=true`. No existing inventory or SSH account is read by the fixtures.

The Linux x86-64 run on 2026-12-31 passed 8 unit tests and 81 CLI tests with no skips. A separate run of `scripts/test-ssh` verified result collection, preservation of stdin across three successive lanes and connection sharing using a local OpenSSH client, one-shot sshd, disposable keys and rsync. That script needs Linux, because macOS lets only root run its sshd.

## Native macOS

On 2026-12-31 the suite passed on an Apple silicon Mac with macOS 27.2: 8 unit tests and 81 CLI tests (one more is only for Linux). A Linux coordinator then ran real jobs on that Mac over SSH, with Apple's own rsync at the far end. Checked there: upload and first run, exit codes and results, a repeat run that sent nothing, Cargo building again after an edit and only then, `--quick`, cancellation, `mine --now` and a dropped connection (each also ended a child under `timeout`), the keep-awake process, the `qos` clamp and `--priority normal`, waiting for the charger with and without `--lid-ok` and `mains_only`, and moving to another machine meanwhile. The readings of `status --probe` for power, memory, disk, idle time and graphics restarts agreed with the system's own tools.

Not checked natively: heat above normal, a real sleep or closed lid, and Intel Macs.

| Area | Host evidence |
| --- | --- |
| Commands and files | 40 saved Python reference cases replay as one integration test. Git overlays, deleted files, immutable input snapshots, result conflicts and transfer recovery have additional tests. |
| Scheduling | Thread and slot budgets, CPU demand estimates, exclusive GPU use, owner priority, avoidance, pins, warm mirrors, legacy locks and 24 submissions in three batches. |
| Ownership | Owner reservations, single-job permission, release, revocation, timed drains, a successful replacement and a destination that never acknowledges. Coordinated local work uses a second disposable inventory. |
| Recovery | Client cancellation, dead waiters, process group termination, a broken connection during execution, interrupted transfers, replay of original inputs and separation of job exits from transport failures. |
| Workers | The transport reports Linux and Darwin on x86-64 and Arm64. Each target uses a host executable as the worker artifact. Tests also refuse an unknown target, wrong OS and missing cross build. |
| Resource policy | Synthetic system command output, restart reports, Linux procfs and stale activity files exercise the same parsers and decisions as real readings. A stand-in checks the systemd scope arguments, and that a job ended at its memory limit is reported as that. |
| Local tooling | Initialization, diagnostic checks, reporting, opt-in probing, staged installation, version activation, rollback, removal and refusal to overwrite another launcher. |

## Check the reference independently

For maintainers with the Python checkout, run the following on Linux.

```sh
cargo build --locked
scripts/compare /path/to/reference --fixture
scripts/compare-pool /path/to/reference
cmp tests/reference.json target/reference.json
```

The comparison copies selected scripts into disposable directories, supplies a fictional inventory and disables SSH and service management. It uses the current files from the specified checkout. The 40 cases matched revision `2a14de9` and the regenerated fixture matched byte for byte. Inspect the generated file before updating the saved cases.

The cases compare exit codes, standard output, returned file contents and selected fields of machine-readable reports. They normalize machine names, changing times and job identifiers. For replay on macOS the native shell and OS capability follow the host. Neither an exact match for every JSON field nor identical terminal messages is implied.

The second comparison runs two fictional worker accounts through a local SSH stand-in. Six cases matched the same revision. They cover initial placement, owner reservation, one-job permission, quick inspection, continued exclusion of ordinary jobs and transport loss. The Rust suite repeats this sequence without needing Python. Separate failure-injection tests interrupt an already running job with and without a reachable receipt.

## Review follow-up

The independent review of the first candidate found six high-priority failures. The fixes have local regression evidence.

| Failure | Regression evidence |
| --- | --- |
| Background descendants escaped the worker permit | Normal return, worker death and caller death all stop the command group. A termination trap has time to save before forced cleanup. |
| A dropped connection could rerun an ordinary command | Confirmed disconnect and missing receipt both return 255 on a non-replayable worker. Intermittent workers retain explicit replay behavior. |
| An exception let a draining machine select itself | A long approved job with no alternative continues running. An actual replacement must confirm capacity before early handoff. |
| Heartbeats queued behind writers | A job survived a 10.6-second lock hold and ran once. Heartbeats read atomically replaced state. |
| Missing snapshot inputs | Tests cover scripts named build, export-ignore attributes, explicit lane paths within skipped directories and credential exclusion diagnostics. |
| SSH cleanup consumed piped input | The real OpenSSH test processes every line in a three-lane input stream. |

Additional checks cover deadline units, nonoverlapping CPU allocation, measured load, worker-wide pause rules before input transfer, concurrent output collection, directory aliases, an offline queue and multiple command arguments. A readiness check is advisory. Resource conditions can still change during a transfer.

## Second review

A second review compared both implementations in full, and reproduced the main suspects against the previous build before changing it.

| Failure | Now |
| --- | --- |
| A child in its own process group, such as anything under `timeout`, kept running after cancellation, an owner stop or the worker's death | A command owns a session. Its descendants, group and session are ended together, also by the watchdog. A daemon that detaches into a session of its own and loses its parent can still escape, as in the reference. |
| `here` hung when its command read a terminal | The session has no background process group, so reads work. |
| A committed source folder named `target` was silently left out | Only a root `target` and folders that carry Cargo's cache tag are. |
| Nested caches such as `ios/build` were deleted before every run, so builds there were never warm | Build folders at any depth, and skipped paths, survive on the worker. |
| Every job read, hashed and copied the whole tree several times | Inputs are stored by content and linked. A repeat run with 4,000 unchanged files (200 MB) went from about 2.7 s to 1.3 s of overhead. The reference takes about 0.3 s to stage and compare the same tree. |
| Each job opened about eight SSH connections | Short calls share one. |
| Waiting jobs failed after 10 seconds of lock contention | Waiters read the published state and lock only for a turn. 40 waiters finished with status under half a second. |
| A worker that was shut down reported its signal as the command's result | It counts as a lost connection. |
| An unreachable coordinator could give exit 1 rather than 75 | The race in the first write is gone. |
| Also missing: rows of exclusive jobs, shared memory of an unreachable worker, builds refused as `--quick`, tools first in the worker's PATH, repeated long-run warnings, cleanup of abandoned uploads | Added. |

## Found on a real Mac

| Failure | Now |
| --- | --- |
| A build kept on a worker didn't notice edits. Every input had a date made from its content, always years old, so Cargo and Make took their last build for current and tested old code. The reference has the same fault. | A changed input gets the worker's time of arrival. Unchanged ones are neither sent nor touched. The last inputs are kept next to the mirror to compare with, which takes their size on disk once more where the filesystem can't share blocks. |
| Pausing a job on macOS killed it, because the system reports a stopped child like an ended one | Only an exit counts as the end. |
| Memory and graphics readings were empty when a job's PATH had no `/usr/sbin` | The system folders are always searched. |
| With `qos` set, no job started while the Mac's owner was active: the clamp was looked for in the wrong folder | It is found, and a test on macOS runs it. |
| Bytes sent were counted as 0 with Apple's rsync | Its wording is understood. |
| A job waiting on a machine without a charger said "waiting for battery" at every check | It names the charger and `--lid-ok`, once. |

## Found with a real systemd

| Failure | Now |
| --- | --- |
| With `systemd_scope`, `systemd-run` 254 and later replaced `${NAME}` in a job's command before the shell saw it, so loop and script variables came out empty | It is told to leave the command alone. |

## Intended differences from the reference

- Files with private-looking names stay out on every machine, not only on those marked for it. `allow_private` sends one.
- `here` refuses to run when the queue is unusable. The reference runs on four threads after 30 seconds.
- Status, ledger and prediction JSON use other field names and explicit units.
- `--prefer-away` exists as `--away` on `run` and `mac` only.
- History, reservations, queues and mirrors start empty. Estimates are unknown until jobs have run.

## Migration boundaries

- The executable, state, inventory, project manifests, environment controls and skill use the new name. There is no automatic import, installation or change to existing queues.
- Status uses coordinator data by default. Live readings require `--probe`. Reports use explicit units and command fingerprints. Consumers of older ledger or status formats need contract checks before rollout.
- Linux uses thread affinity and supports an opt-in systemd scope. Owner coordination fails closed when a configured coordinator is unreachable. The default transfer mode excludes common credential names and refuses unsafe paths.
- Externally visible side effects cannot be made exactly once across a network partition. Only replay safe work. Test longer interruptions, actual sleep and recovery, disk pressure, large repositories and sustained mixed workloads before deployment.
- Host tests cannot validate a foreign executable, physical power transitions, GPU resets, native CPU enforcement, or OS-specific SSH and rsync installations. Qualify release binaries on each supported native target before declaring them ready.

## Before publication

- [x] Review the first candidate and add regression coverage for the high-priority failures.
- [x] Independently verify the fixes of the first review, and fix what that found.
- [x] Audit dependency licenses. All 65 locked packages are available under MIT, Apache-2.0 or Unlicense terms, one with Unicode-3.0 data.
- [x] Check names. `cfleet` and `compute-fleet` were unregistered on crates.io, PyPI, npm and Homebrew on 2026-12-31. Another small project has a command called `cfleet`.
- [x] Build a Linux x86-64 archive with `scripts/package`, verify its checksum and test installation, upgrade and rollback from it.
- [x] Qualify on a real Apple silicon Mac: SSH with Apple's rsync, power, graphics counters, the `qos` clamp and keep-awake.
- [ ] Qualify on a real Mac: sleep and a closed lid.
- [x] License the project under MIT.
- [ ] Turn on private vulnerability reporting when the repository becomes public, scan the candidate history and release artifacts, and review the example configuration.
- [x] Build a macOS Arm64 archive and test installation and removal from it. `scripts/package` keeps the builder's home path out of the executable.
- [ ] Build and test the macOS x86-64 and Linux Arm64 archives.
- [ ] Obtain explicit approval for visibility changes and separately for any deployment or migration.

## V2

- Evaluate opt-in resident workers with live resource updates and reconnectable jobs. Retain the V1 SSH path and benchmark both modes.
- Add native Windows workers and coordinators. Cover process trees, locking, quoting, ACLs, power and GPU signals, packaging and service lifecycle. WSL remains a Linux target.

## Dependency notices

With the locked crates cached, run `scripts/notices > target/THIRD-PARTY-NOTICES.txt` from the repository root. The script uses Python 3 and offline Cargo metadata to collect build and runtime license files for both Linux and macOS targets. It fails when a package has no license file to include. In the local check, the 56 package versions matched the union of the four Cargo dependency trees and a second run produced identical bytes. Review the generated text with the release artifacts. It covers dependencies only. The project's own license is in `LICENSE`.
