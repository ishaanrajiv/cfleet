# V1 verification

V1 targets Linux and macOS with one-shot SSH workers. The host suite is the development gate. Native release qualification, public distribution and migration each require separate decisions.

## Reproduce on one host

Run `scripts/test` from this repository. It needs stable Rust with rustfmt and Clippy, Git, tar, rsync 3 and a SHA-256 utility. Cargo can use cached crates with `CARGO_NET_OFFLINE=true`. No existing inventory or SSH account is read by the fixtures.

The Linux x86-64 run on 2026-12-31 passed 7 unit tests and 68 CLI tests with no skips. A separate run of `scripts/test-ssh` verified result collection and preservation of stdin across three successive lanes using a local OpenSSH client, one-shot sshd, disposable keys and rsync. No connection to an external machine was made.

| Area | Host evidence |
| --- | --- |
| Commands and files | 40 saved Python reference cases replay as one integration test. Git overlays, deleted files, immutable input snapshots, result conflicts and transfer recovery have additional tests. |
| Scheduling | Thread and slot budgets, CPU demand estimates, exclusive GPU use, owner priority, avoidance, pins, warm mirrors, legacy locks and 24 submissions in three batches. |
| Ownership | Owner reservations, single-job permission, release, revocation, timed drains, a successful replacement and a destination that never acknowledges. Coordinated local work uses a second disposable inventory. |
| Recovery | Client cancellation, dead waiters, process group termination, a broken connection during execution, interrupted transfers, replay of original inputs and separation of job exits from transport failures. |
| Workers | The transport reports Linux and Darwin on x86-64 and Arm64. Each target uses a host executable as the worker artifact. Tests also refuse an unknown target, wrong OS and missing cross build. |
| Resource policy | Synthetic system command output, restart reports, Linux procfs and stale activity files exercise the same parsers and decisions as real readings. A stand-in checks the systemd scope arguments. |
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

Additional checks cover deadline units, nonoverlapping CPU allocation, measured load, worker-wide pause rules before input transfer, concurrent output collection, directory aliases, an offline queue and multiple command arguments. A readiness check is advisory. Resource conditions can still change during a transfer. The new watchdog covers processes in the command group. A program that creates an independent session can escape group cleanup. The macOS driver counter, taskpolicy clamp and keep-awake process still need native verification. No independent re-review of these fixes has been performed.

## Migration boundaries

- The executable, state, inventory, project manifests, environment controls and skill use the new name. There is no automatic import, installation or change to existing queues.
- Status uses coordinator data by default. Live readings require `--probe`. Reports use explicit units and command fingerprints. Consumers of older ledger or status formats need contract checks before rollout.
- Linux uses thread affinity and supports an opt-in systemd scope. Owner coordination fails closed when a configured coordinator is unreachable. The default transfer mode excludes common credential names and refuses unsafe paths.
- Externally visible side effects cannot be made exactly once across a network partition. Only replay safe work. Test longer interruptions, actual sleep and recovery, disk pressure, large repositories and sustained mixed workloads before deployment.
- Host tests cannot validate a foreign executable, physical power transitions, GPU resets, native CPU enforcement, or OS-specific SSH and rsync installations. Qualify release binaries on each supported native target before declaring them ready.

## Before publication

- [x] Review the first candidate and add regression coverage for the high-priority failures.
- [ ] Independently verify the fixes and complete native release qualification.
- [ ] Choose a project license, audit dependency licenses, check package and command names, and add the license text.
- [ ] Verify private vulnerability reporting, scan the candidate history and release artifacts, and review the example configuration.
- [ ] Build matching coordinator and worker artifacts, verify checksums and test clean installation, upgrade and rollback.
- [ ] Obtain explicit approval for visibility changes and separately for any deployment or migration.

## V2

- Evaluate opt-in resident workers with live resource updates and reconnectable jobs. Retain the V1 SSH path and benchmark both modes.
- Add native Windows workers and coordinators. Cover process trees, locking, quoting, ACLs, power and GPU signals, packaging and service lifecycle. WSL remains a Linux target.

## Dependency notices

With the locked crates cached, run `scripts/notices > target/THIRD-PARTY-NOTICES.txt` from the repository root. The script uses Python 3 and offline Cargo metadata to collect build and runtime license files for both Linux and macOS targets. It fails when a package has no license file to include. In the local check, the 56 package versions matched the union of the four Cargo dependency trees and a second run produced identical bytes. Review the generated text with the release artifacts. It covers dependencies only. The project's own license remains undecided.
