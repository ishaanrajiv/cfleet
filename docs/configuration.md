# Reference

Every setting and command in detail. The [README](../README.md) is enough to start.

- [Machines](#machines)
- [Project settings](#project-settings)
- [Operate the queue](#operate-the-queue)
- [Versions and rollback](#versions-and-rollback)

## Machines

`cfleet add <ssh-name>` writes an entry after checking the machine. Everything below can be added to it by hand, in `~/.config/cfleet/machines.toml`. `cfleet doctor` then says whether it still works. To take a machine out for a while, set `enabled = false`. To remove it, delete its block.

`CFLEET_HOME` moves the state directory. It must be an absolute path outside every project.

```toml
[machine.builder]
label = "Build box"
description = "The tower under the desk"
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

`label` and `description` are for people: the [API](api.md) gives them to dashboards, and commands still take the name (`builder`). Both are optional.

A job goes to the machine with room where it will probably end first. cfleet learns that by itself, see [which machine is faster](#which-machine-is-faster). Where it can't tell, or the difference is small, lower `order` wins. Machines with the same `order` share the work: a job goes to the one with the smaller share of its threads in use. Before that, `cfleet run` takes a lane back to the one of them where it last ran, within 14 days, so its build files are used again. A failed run counts too. If that machine has no room, the job goes to another at once. `cfleet mac` takes a lane back to the Mac where it ran within the last half hour, passed or failed, whatever the `order`. So that it learns about all of them, an idle machine that has done little of that kind of work goes before one that has done more. Each machine has a total thread budget and a slot limit. A job can start with half its capped request. `gpu_slots` limits concurrent GPU jobs. `may` accepts cpu, draw, timing and cuda. A machine can also specify `enabled = false` or a `never` regex. Use `status --probe` to sample current CPU, memory and power readings. Probing connects to enabled machines and may upload a worker. Plain `status` and `where` read coordinator state only.

A Mac on battery starts no jobs. They wait for the charger or go to another machine, and what already runs goes on. `--on-battery` starts one job anyway. In the machine's limits, `battery_ok = true` makes that the rule. With `mains_only = true` not even `--on-battery` starts a job there, and a running job pauses and is stopped after `battery_grace_secs` (300 by default) without the charger.

Lanes are kept under `~/.cache/cfleet/mirrors`, in folders with hashed names. Set `mirrors = "work"` for a machine to keep them in `~/work/<project>-<lane>` there, for example because other scripts open what was built. A folder that already has that name becomes the lane: its files are replaced by the project's, and what builds left in it stays.

### Which machine is faster

One machine is often faster at one kind of work and slower at another, so `cfleet run` and `cfleet mac` go by what the ledger says. There is nothing to set up, and it stays on the coordinator.

- **Kinds.** A kind is the programs a command runs, such as `cargo test`, `ffmpeg` or `scripts/render`. Other arguments don't count, and a line with `$(...)`, `${...}` or the like has no kind unless you give it one. Machines are compared through commands of a kind that ran on several of them. Until there are any, a kind counts like all other work, and a new machine like the average one. Each difference is believed more as matching runs add up. Runs fade within days, so a machine that got slower or faster is noticed.
- **Busy machines.** Each run records how many cores everything else on the machine used meanwhile, whether cfleet started it or not. What that does to a run is learned for each machine and taken off, so one that was full when it was measured doesn't count as slow. What runs there when a job is placed counts again.
- **Moving has a price.** The time to send files and to build in an empty lane is learned for each project, and a lane that has its files elsewhere stays unless the move pays.
- **When it goes before the order.** The other machine must have room now and end the job at least a fifth sooner, and by more than 5 seconds. Reservations, `free`, `avoid`, `--on`, and what a machine may run always go first. A job doesn't wait for a faster machine that is full.

`cfleet where run <lane> '<command>'` shows when the job would be done on each machine, and whether that was measured there, scaled from another machine or is a rough guess. `--json` has it as `finish`, `expect` and `basis`.

Give a kind a name in the project's settings where the guess is too coarse or too fine, for example if one script does very different things, or for targets such as `make film`, which count as `make`. The same name in several projects is one kind:

```toml
[kinds]
encode = '^scripts/video .*--encode'
```

`speed = 2` for a machine says that it is about twice as fast as the others, until there are runs to go by. Set top-level `by_speed = false` to go by `order` alone.

Set top-level `project_file = "other.toml"` if your projects already keep these settings under another name. `cfleet.toml` wins where a folder has both.

Set top-level `failed_output_kb = 16` to keep the last 16 KB that a failed job printed, up to 1024. Without it nothing is kept. See [failed jobs](#failed-jobs), and consider first that output can hold secrets.

An optional `[machine.builder.limits]` table supports `min_memory_percent`, `min_disk_gb`, `max_cache_gb`, `cores` and `max_jobs`. The last two let measured CPU demand admit additional work. On macOS a job's demand includes the simulators whose device identifier its commands name. Linux narrows CPU affinity to the allocation and can also use `systemd_scope = true` on a host with a working user manager. With it, `job_memory_gb = 8` limits what one job may hold, plus a quarter as much in swap. A job that reaches its limit ends with exit code 249 and says why. `--memory 12` sets another limit for one job. On macOS, `max_heat`, `max_restarts`, `away_secs` and `present_slots` control heat, graphics and owner activity. Set `keep_awake = true` to request an idle sleep assertion or `qos = "background"` to clamp ordinary jobs during owner activity. A configured `activity_file` must contain `idle` and be refreshed within 30 seconds.

Set `leaves = true` for an intermittent worker only when jobs can be replayed after losing the SSH connection. The default is to stop and return 255 on connection loss. An unacknowledged attempt goes into `unconfirmed/` and is excluded from later result collection. For a replayable job without a completion record, the coordinator waits for the previous heartbeat lease to expire before retrying. Set top-level `offline_wait_secs` to adjust the default 180-second retry window for unreachable workers.

SSH uses the system client and existing host verification. The short calls around a job share one connection per worker, which closes a minute after the last. A worker that doesn't answer is passed over by later jobs for 30 seconds, or for 5 minutes with `leaves = true`, while another machine can take them. So is one whose connection drops under a job for the second time within an hour: for 5 minutes, then 10, then 15. A replayable job that may run nowhere else waits as long. The worker account needs a POSIX shell, Bash on Linux or zsh on macOS, rsync (3, or the one that comes with macOS) and either sha256sum or shasum. The first run uploads an executable into the account's private cache, checks its SHA-256 digest and runs it over SSH. It exits with the job. No service or manual worker installation is required. Release archives bring the builds for all three platforms. In a build from source, put one of the same revision at `$CFLEET_HOME/workers/<os>-<arch>/cfleet` (linux-x86_64, linux-aarch64 or macos-aarch64).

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

Unlisted lanes send the filtered working tree. Listed lanes start with a private Git index of HEAD and replace the listed paths from the working tree, including deletions. Explicit lane paths take precedence over `skip`. Git export attributes do not remove committed inputs. Folders named `.build`, `build`, `out`, `__pycache__` and `.swiftpm` are never sent, at any depth, nor is a `target` folder at the root or one that Cargo made. What a build leaves in them stays on the worker for the next run of that lane, as do paths under `skip`. In `skip`, `*` stands for any part of a name and `?` for one character, so `build-*` leaves out every folder at the root whose name starts that way. `--also "src tests"` adds paths to nonempty lanes. Empty lists always send HEAD. Use `stage <lane> <new-folder>` or `stage <root> <new-folder> own [paths...]` to prepare inputs and `run <lane> --from <folder> '<command>'` to reuse them. `stage` lets you inspect a snapshot outside the source tree. Files with names that usually hold secrets are left out with a message. List a path in `allow_private` to send it, such as `allow_private = ["tests/fixtures/ca.pem"]`. The filters are documented in [SECURITY.md](../SECURITY.md).

Snapshots link to one stored copy of each distinct file under the state directory, so an unchanged tree is neither read nor copied again. Stored files unused for 14 days are removed.

A remote Linux worker needs an explicit declaration through `linux`, matching requirements (including `any`), or a reasoned pin. A pin cannot override a capability, project or worker restriction. `where` reports a local prediction and does not connect to workers.

Job scripts see `CFLEET_MACHINE`, `CFLEET_THREADS` and their `FLEET_*` equivalents. `--env NAME=value` overrides a project default. `--who <name>`, or `CFLEET_WHO` in the environment of a tool that starts jobs, says who runs a job. `status --threads` shows it and the API gives it as `submitted_by`. Values beginning with `~/` expand on the worker. Pass `--why` with a pin to record the reason. `--quick` inspects a mirror without updating files, with a 20-second maximum. With `cfleet run` it goes to the machine where the lane last ran, whatever the `order`, and waits if an exclusive job runs there. `--on` names another machine. A command that builds or tests takes a normal turn instead. `queue <machine> --dir <folder> -- '<command>'` runs directly in an existing directory.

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
cfleet api status
```

- `api` and `serve` give the same facts as documented JSON, with the state of each machine. See [the API](api.md). With a `coordinator`, `api` asks it, and `serve` runs there.
- `mine` blocks new ordinary admissions. Quick inspection can still run. A bare delay means minutes, fractional units such as `1.5h` work, and the reservation period starts at the deadline. With `--in`, a job expected to overrun seeks a replacement slot first. The estimate uses successful attempts from the past 14 days. Unknown durations run up to the deadline. `--now` requests cancellation immediately. The supervisor polls for changes. Network delays can affect enforcement.
- `--alone` empties a machine. Consecutive exclusive jobs follow each other directly for up to 5 minutes, so it is emptied once.
- `--owner` prioritizes work. `--allowed "reason"` records the owner's permission for one job to use a reserved machine. If several are reserved, select one with `--on`. A later owner deadline applies to this job too.
- Jobs stopped for the owner restart from their original snapshot. Work in memory is lost. A pinned job waits until its machine is released. A stopped `here` command returns 250 for its caller to handle.
- `avoid` is a temporary project preference that also applies to waiting jobs. An explicit pin or a sole eligible machine still works. `free` prefers a machine across projects. An owner reservation clears that preference.
- Changed regular files in `out/` come back to the caller under `out/<lane>/` after the command. Use `--fetch all` for all results. Concurrent returns to the same path are serialized. The last return replaces an unchanged output from an earlier job. A newer local edit blocks replacement. If the transfer fails, or the process that waits is killed just as the command ends, a receipt stays for `cfleet fetch <lane>`. Exit 249 denotes a job ended at its memory limit, 252 a missing result, 253 an exhausted send retry. Check the ledger's ending because the command can return those same codes.
- Stopping a job ends everything it started. When it ends by itself, only what has left its session stays, such as a build server that serves the next job too.
- Jobs can restart. Only use restartable commands. The [security notes](../SECURITY.md) describe trust, retention and operating limits.

### Failed jobs

With `failed_output_kb` in `machines.toml`, `cfleet failed` lists the failed jobs whose output is kept, each with its last line, and `cfleet failed <id>` prints the end of one. `--json` gives all of them with project, lane, machine, time, ending, exit code and output.

- It covers `run`, `mac`, `here` and `queue`, each attempt on its own: failed, timed out, out of memory, lost or not fetched. Jobs that passed, were stopped or cancelled, or ran with `--quick` leave nothing.
- The files are in `failed/` in the state directory, readable by your account only. The newest 200 stay, for 14 days at most.
- What a job prints passes through cfleet on its way to you. A local job that prints to a terminal, or to a file it could seek in (`> file`, unlike `>> file` or a pipe), keeps that to itself, and that part isn't kept.

### Errors of cfleet

What goes wrong in cfleet itself, rather than in a job's command, is kept in `~/.config/cfleet/errors.jsonl`: refused options, unreadable settings, lost connections, failed transfers and crashes. Each line has the time, the version, the folder and the message.

## Versions and rollback

`cfleet install` copies the program it is run from into `~/.local/share/cfleet/versions` and points `~/.local/bin/cfleet` at it. Running jobs keep the version they started with. `cfleet version` lists what is there.

```sh
cfleet install --back            # the version before
cfleet install --use <digest>    # a particular one
cfleet install --uninstall       # removes the launcher; versions, settings and records stay
```

`--prefix <folder>` uses another place than `~/.local`. `--skill-dir <folder>` also writes the agent skill there.

To remove everything, uninstall, then delete `~/.local/share/cfleet` and `~/.config/cfleet` here and `~/.cache/cfleet` on each machine. Fetch any results you still need first.
