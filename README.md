# Compute Fleet

Run builds, tests and other commands across your own machines. `cfleet` admits work according to available slots and thread budgets. A machine can be reserved for its owner while a job waits for another place.

**Private development build.** V1 targets Linux and macOS over SSH. The [release checklist](docs/parity.md) tracks what has been tested and what still blocks migration. Production use and public distribution are pending.

## Try a local job

Build with stable Rust (edition 2024), Git, tar, rsync 3 and OpenSSH. Use a new directory for the demo. Nothing is installed on your PATH.

```sh
cargo build --locked
repo=$PWD
mkdir -p target/demo/project
export CFLEET_HOME="$repo/target/demo/state"
cfleet="$repo/target/debug/cfleet"
cd target/demo/project
"$cfleet" init
"$cfleet" init --project
"$cfleet" doctor
"$cfleet" here -t 2 -- echo 'allocated {threads} threads'
"$cfleet" where run check 'echo hello'
"$cfleet" run check 'mkdir -p out && echo "$CFLEET_MACHINE" > out/machine'
cat out/check/machine
"$cfleet" ledger --jobs --json
```

`here` runs an argument vector in your directory. `run` takes one shell command, snapshots a project and runs in a reusable directory for that lane. `mac` further restricts placement to macOS. Use a distinct project name per independent project. Checkouts with the same project name share mirrors and policy.

## Configure a pool

The default state directory is `~/.config/cfleet`. Set `CFLEET_HOME` to an absolute directory outside every project to isolate a pool. The inventory lives in `$CFLEET_HOME/machines.toml`. Initialization creates one local machine and refuses to replace an existing file.

For example, add this section to that inventory after setting up an SSH alias on a **trusted** test account.

```toml
[machine.builder]
ssh = "build-box"
os = "linux"
threads = 8
most = 4
slots = 2
gpu_slots = 0
has = ["rust"]
may = ["cpu"]
order = -1
```

Lower order wins. Each machine has a total thread budget and a slot limit. A job can start with half its capped request. `gpu_slots` limits concurrent GPU jobs. `may` accepts cpu, draw, timing and cuda. A machine can also specify `enabled = false` or a `never` regex. Use `status --probe` to sample current CPU, memory and power readings. Probing connects to enabled machines and may upload a worker. Plain `status` and `where` read coordinator state only.

A Mac on battery starts no jobs. They wait for the charger or go to another machine, and what already runs goes on. `--lid-ok` starts one job on battery anyway. With `mains_only = true` in the machine's limits not even that starts one there, and a running job pauses and is stopped after `battery_grace_secs` (300 by default) without the charger.

An optional `[machine.builder.limits]` table supports `min_memory_percent`, `min_disk_gb`, `max_cache_gb`, `cores` and `max_jobs`. The last two let measured CPU demand admit additional work. Linux narrows CPU affinity to the allocation and can also use `systemd_scope = true` on a host with a working user manager. With it, `job_memory_gb = 8` limits what one job may hold, plus a quarter as much in swap. A job that reaches its limit ends with exit code 249 and says why. `--memory 12` sets another limit for one job. On macOS, `max_heat`, `max_restarts`, `away_secs` and `present_slots` control heat, graphics and owner activity. Set `keep_awake = true` to request an idle sleep assertion or `qos = "background"` to clamp ordinary jobs during owner activity. A configured `activity_file` must contain `idle` and be refreshed within 30 seconds.

Set `leaves = true` for an intermittent worker only when jobs can be replayed after losing the SSH connection. The default is to stop and return 255 on connection loss. An unacknowledged attempt goes into `unconfirmed/` and is excluded from later result collection. For a replayable job without a completion record, the coordinator waits for the previous heartbeat lease to expire before retrying. Set top-level `offline_wait_secs` to adjust the default 180-second retry window for unreachable workers.

SSH uses the system client and existing host verification. The short calls around a job share one connection per worker, which closes a minute after the last. A worker that doesn't answer is passed over by later jobs for 30 seconds, or for 5 minutes with `leaves = true`, while another machine can take them. The worker account needs a POSIX shell, Bash on Linux or zsh on macOS, rsync (3, or the one that comes with macOS) and either sha256sum or shasum. The first run uploads an executable into the account's private cache, checks its SHA-256 digest and runs it over SSH. It exits with the job. No service or manual worker installation is required. A same-platform worker reuses the coordinator build. For other targets, supply a matching build from this revision at `$CFLEET_HOME/workers/<os>-<arch>/cfleet` (linux or macos, x86_64 or aarch64). Cross-platform release bundles are still pending.

For people who also work directly on a worker, an optional top-level `coordinator = "scheduler"` SSH alias enables coordinated `here` calls. Configure the same machine name and capacity on both sides. The coordinator must have this build at `~/.local/bin/cfleet`. Local commands keep their input, paths and environment on the worker. Admission, revocation and accounting travel over one SSH session. If the coordinator is unreachable, `status` and `ledger` show local records. New coordinated work and owner changes return 75. Use `here status` or `here ledger` for explicitly local reports.

## Project settings

`cfleet.toml` is discovered from the current folder up. Keep secrets out of this file. A project might use the following settings.

```toml
name = "example"
skip = ["private"]
linux = '^cargo '
draws = '^render '
never_draws = '^cargo check'

[lanes]
verify = ["src", "tests"]
release = []

[needs]
rust = '^cargo '

[only]
builder = '^render '

[env]
MODE = "test"
```

Unlisted lanes send the filtered working tree. Listed lanes start with a private Git index of HEAD and replace the listed paths from the working tree, including deletions. Explicit lane paths take precedence over `skip`. Git export attributes do not remove committed inputs. Folders named `.build`, `build`, `out`, `__pycache__` and `.swiftpm` are never sent, at any depth, nor is a `target` folder at the root or one that Cargo made. What a build leaves in them stays on the worker for the next run of that lane, as do paths under `skip`. `--also "src tests"` adds paths to nonempty lanes. Empty lists always send HEAD. Use `stage <lane> <new-folder>` or `stage <root> <new-folder> own [paths...]` to prepare inputs and `run <lane> --from <folder> '<command>'` to reuse them. `stage` lets you inspect a snapshot outside the source tree. Files with names that usually hold secrets are left out with a message. List a path in `allow_private` to send it, such as `allow_private = ["tests/fixtures/ca.pem"]`. The filters are documented in [SECURITY.md](SECURITY.md).

Snapshots link to one stored copy of each distinct file under the state directory, so an unchanged tree is neither read nor copied again. Stored files unused for 14 days are removed.

A remote Linux worker needs an explicit declaration through `linux`, matching requirements (including `any`), or a reasoned pin. A pin cannot override a capability, project or worker restriction. `where` reports a local prediction and does not connect to workers.

Job scripts see `CFLEET_MACHINE`, `CFLEET_THREADS` and their `FLEET_*` equivalents. `--env NAME=value` overrides a project default. Values beginning with `~/` expand on the worker. Pass `--why` with a pin to record the reason. `--quick` inspects a mirror without updating files, with a 20-second maximum. A command that builds or tests takes a normal turn instead. `queue <machine> --dir <folder> -- '<command>'` runs directly in an existing directory.

Use `seed` for a relative cache folder copied from another lane when a mirror is cold. Immutable GPU assets require the same `shared` path in both the project and inventory. A regular worker contributes assets and an intermittent worker receives them. The optional `playing` shell command is retained on the worker and pauses every project there while it returns success. Submitting a regular job for the same project with the rule removed clears it. `tools` identifies additional rendering commands and `old_locks` names a legacy slot lock prefix.

## Operate the queue

```sh
cfleet status --threads
cfleet where run verify 'cargo test' --json
cfleet run verify -t 4 'cargo test -j {threads}'
cfleet run verify --on builder --why "compare timings" 'cargo test'
cfleet mine builder --in 10m
cfleet mine builder --off
cfleet avoid builder --hours 1 --why "release build"
cfleet avoid builder --off
cfleet free builder --hours 2
cfleet free auto
cfleet ledger 24 --ends --files --repeats
```

- `mine` blocks new ordinary admissions. Quick inspection can still run. A bare delay means minutes, fractional units such as `1.5h` work, and the reservation period starts at the deadline. With `--in`, a job expected to overrun seeks a replacement slot first. The estimate uses successful attempts from the past 14 days. Unknown durations run up to the deadline. `--now` requests cancellation immediately. The supervisor polls for changes. Network delays can affect enforcement.
- `--alone` empties a machine. Consecutive exclusive jobs follow each other directly for up to 5 minutes, so it is emptied once.
- `--owner` prioritizes work. `--allowed "reason"` records the owner's permission for one job to use a reserved machine. If several are reserved, select one with `--on`. A later owner deadline applies to this job too.
- Jobs stopped for the owner restart from their original snapshot. Work in memory is lost. A pinned job waits until its machine is released. A stopped `here` command returns 250 for its caller to handle.
- `avoid` is a temporary project preference that also applies to waiting jobs. An explicit pin or a sole eligible machine still works. `free` prefers a machine across projects. An owner reservation clears that preference.
- Changed regular files in `out/` come back to the caller under `out/<lane>/` after the command. Use `--fetch all` for all results. Concurrent returns to the same path are serialized. The last return replaces an unchanged output from an earlier job. A newer local edit blocks replacement. A failed transfer leaves a receipt for `cfleet fetch <lane>`. Exit 249 denotes a job ended at its memory limit, 252 a missing result, 253 an exhausted send retry. Check the ledger's ending because the command can return those same codes.
- Jobs can restart. Only use restartable commands. The [security notes](SECURITY.md) describe trust, retention and operating limits.

## Installation and rollback

Running the built executable requires no installation. To try an independent versioned installation, choose an empty absolute prefix. `cfleet install --prefix <prefix>` makes a managed launcher in its `bin/` directory. `scripts/package` builds an archive and its checksum for the current host. Use `cfleet version --prefix <prefix>` to inspect builds. Add `--back`, `--use <digest>` or `--uninstall` to the install command to roll back, select a build or remove the launcher. Builds and user data stay on disk. Only an explicit `--skill-dir <directory>` installs the optional assistant instructions.

## Development

Run `scripts/test` on the host for formatting, linting and all Rust tests. The suite creates disposable state and SSH stand-ins. It replays the checked-in reference cases and exercises Linux and macOS target selection on the same host. No second computer, service, private checkout or cloud runner is required.

For an optional real OpenSSH check, run `cargo build --locked` and `scripts/test-ssh`. The script runs a one-shot local sshd through a pipe with disposable keys. It opens no port. See [the test checklist](docs/parity.md) for the comparison method and the limits of these checks.

## License

[MIT](LICENSE). Release archives include the licenses of the dependencies in `THIRD-PARTY-NOTICES.txt`.
