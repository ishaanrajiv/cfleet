# Compute Fleet

Run builds, tests and other commands across your own machines. `cfleet` admits work according to available slots and thread budgets. A machine can be reserved for its owner while a job waits for another place.

**Private development build.** V1 targets Linux and macOS over SSH. The [release checklist](docs/parity.md) tracks what has been tested and what still blocks migration. Production use and public distribution are pending.

## Try a local job

Build with stable Rust (edition 2024), Git, tar, rsync and OpenSSH. Use a new directory for the demo. Nothing is installed on your PATH.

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

Lower order wins. Each machine has a total thread budget and a slot limit. A job can start with half its capped request. `gpu_slots` limits concurrent GPU jobs. `may` accepts cpu, draw, timing and cuda. A machine can also specify `enabled = false` or a `never` regex. The inventory describes configured capacity. It does not measure unrelated load.

SSH uses the system client and existing host verification. The worker account needs a POSIX shell, rsync and either sha256sum or shasum. The first run uploads an executable into the account's private cache, checks its SHA-256 digest and runs it over SSH. It exits with the job. No service or manual worker installation is required. A same-platform worker reuses the coordinator build. For other targets, supply a matching build from this revision at `$CFLEET_HOME/workers/<os>-<arch>/cfleet` (linux or macos, x86_64 or aarch64). Cross-platform release bundles are still pending.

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

Unlisted lanes send the filtered working tree. Listed lanes start with the Git archive of HEAD and replace the listed paths from the working tree, including deletions. `--also` adds another path. `stage` lets you inspect a snapshot outside the source tree. The filters are documented in [SECURITY.md](SECURITY.md).

A remote Linux worker needs an explicit declaration through `linux`, matching requirements (including `any`), or a reasoned pin. A pin cannot override a capability, project or worker restriction. `where` reports a local prediction and does not connect to workers.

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

- `mine` blocks new admissions. With `--in`, a job expected to overrun seeks a replacement slot first. The estimate uses successful attempts from the past 14 days. Unknown durations run up to the deadline. `--now` requests cancellation immediately. The supervisor polls for changes. Network delays can affect enforcement.
- Jobs stopped for the owner restart from their original snapshot. Work in memory is lost. A pinned job waits until its machine is released. A stopped `here` command returns 250 for its caller to handle.
- `avoid` is a temporary project preference that also applies to waiting jobs. An explicit pin or a sole eligible machine still works. `free` prefers a machine across projects. An owner reservation clears that preference.
- Changed regular files in `out/` come back to the caller under `out/<lane>/` after the command. Use `--fetch all` for all results. A failed transfer leaves a receipt for `cfleet fetch <lane>`. Exit 252 denotes a missing result, 253 an exhausted send retry. Check the ledger's ending because the command can return those same codes.
- Jobs can restart. Only use restartable commands. The [security notes](SECURITY.md) describe trust, retention and operating limits.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -- --test-threads=3
scripts/test-ssh
```

The Rust tests create temporary homes and a local SSH stand-in. The optional Linux script needs a debug build and an unprivileged OpenSSH server executable. It connects one-shot processes over a pipe with fresh keys. It opens no network listener.
