# Changes

Versions follow [semantic versioning](https://semver.org). Before 1.0, a minor version may change commands or settings, and says so here.

Use builds of one version on all sides. `cfleet` sends its own build to the other machines, so updating the coordinator is enough.

## 0.6.0 (2027-01-02)

- Making room no longer deletes a folder that isn't the lane any more. With `mirrors` set, cfleet remembered only where a lane was, so a folder of yours that later had that name could go. It now also checks that it is the same folder, and leaves a lane from before this version alone until it is used again. A disk that can't be read no longer counts as a full one.
- `cfleet fetch` brings results only to the checkout that ran the job, or to another one if that is gone. From a second checkout it replaced older files there, and the first couldn't get its results any more. This also holds if another folder took the checkout's place while the job ran.
- A folder from `cfleet stage` is always a copy. Below the state directory its files were links to the kept inputs, so editing one changed what later jobs got.
- A `skip` with `[` or `\` in it also protects what a job made there. The next run deleted it. So did a `?` that stands for a letter such as `é`.
- `cfleet queue --dir` and `cfleet run` wait for each other if they use the same folder. Update while no `cfleet queue --dir` job is running, as an older one doesn't know this.
- A damaged line in the ledger costs only that line. After a power cut, half a line could take the next record with it, or keep `run`, `here` and even `mine` from working. Each record is now on the disk before the next step.
- `cfleet failed` also shows the output of a job that had to wait for a machine's owner first.
- `cfleet failed` keeps the last error even if much other output came at the same moment, which could push it out.
- `/api/v1/events` no longer misses a job that ended just as the ledger was shortened.
- `ledger`, `mine` and `here` read the ledger before or after they have the queue to themselves. With a long one, all other jobs waited meanwhile.
- A job stops in time also while the system is slow to answer cfleet's questions about power, heat, memory or disk. Such a question could hold up the stop for so long that the job was already running somewhere else. Each now has 10 seconds, and without an answer the last one counts.
- Stopping a job also ends what it started in a session of its own if the worker is killed or the parents of that process have ended. On a Mac this doesn't find the system's own programs without parents, such as `/bin/sleep`. A server that a job leaves behind when it ends by itself stays, as before.
- If the process that waits for a job is killed just as the job ends, `cfleet fetch` still gets the results.
- `cfleet fetch` collects what it can when one of several results isn't there yet, and older results don't replace those of a later job.
- `--fetch all` returns nothing for an attempt that never began. It could bring back the files of an earlier job.
- A job that removes its `out/` keeps its exit code. It ended with 1, and its results could never be collected.
- Results come back whole or not at all. If the disk was full, a file couldn't be read or you had edited one of them, part of them could replace older ones. An edit made while they arrive is kept too.
- The CPU time and memory in the ledger are the job's alone. cfleet's own questions to the system were counted too.
- The API gives a Mac's CPU use from the first answer on. It was sometimes empty.
- An `--alone` job no longer starts beside a `--quick` one. While it waits for the last of those, no new one starts.
- A waiting job doesn't go to a machine that was disabled or removed meanwhile.
- Two jobs that each run something in the other's lane no longer wait for each other forever. The second of these runs ends at once and says why. The same goes for `cfleet queue --dir` in a folder that a job around it has.
- `cfleet queue` keeps several arguments apart, as its help says: `-- printf '%s' 'a b'` has two. They were joined into one command for the shell. To use the shell's `$NAME` or `&&`, give the whole command as one argument.

## 0.5.0 (2027-01-02)

- A job goes to the machine where it will probably end first. cfleet learns from its ledger how fast each machine is for each kind of work, such as `cargo test` or `ffmpeg`, what sending files and an empty lane cost, and how much a busy machine slows a job down. **This changes what `order` means:** it decides only where the difference is small or not known yet. Before, a job always went to the lowest `order` with room, however slow that machine was. Set `by_speed = false` at the top of `machines.toml` to keep that.
- `cfleet where` says when a job would be done on each machine, and what that rests on.
- New settings, both optional: `speed` for a machine, a first guess until there are runs to go by, and `[kinds]` in a project, to name kinds of work. Older versions refuse files that have them: update first.
- Records say what kind of work ran (`kind`) and how many cores everything else on the machine used meanwhile (`others`).
- Idle machines with the same `order` take turns at a kind of work until each has done some. The first by name got every job while nothing else ran.
- `cfleet add` also finds bun, uv, Python, ffmpeg, Blender and Docker. For a machine you added before, put them in its `has` by hand.

## 0.4.0 (2027-01-02)

- Machines with the same `order` share the work. A job goes to the one with the smaller share of its threads in use. Before, the first by name got every job until it was full. `order` is 0 if you don't set it, so this is the default. To fill one machine first, give it a lower `order`.
- `cfleet run` takes a lane back to the machine where it last ran, if that one has room, so a build there goes on from its files. Any other job on that machine sent the lane to one of the same `order`, where it built from nothing. A failed run counts as well, and runs of the last 14 days do. A lower `order`, `free`, `avoid`, `--on` and reservations still go first.
- `cfleet run <lane> --quick` looks on the machine where the lane last ran, and waits for it if need be. On another it ran in an empty folder, and `ls` passed without showing anything.
- `cfleet mac` also takes a lane back to the Mac where it failed within the last half hour. Only a run that passed counted, so the run after a fix could build from nothing on another Mac. A look with `--quick` no longer counts: it builds nothing.
- Stopping a job also stops what it started in a session of its own, for example with `setsid`. Such a process could stay behind once the job's shell had ended, and the job moved to another machine only after it was done.

## 0.3.0 (2027-01-01)

- `failed_output_kb = 16` at the top of `machines.toml` keeps the last 16 KB that a failed job printed. `cfleet failed` lists them and `cfleet failed <id>` prints one. It is off by default, because output can hold secrets. Older versions refuse a `machines.toml` that has it: update first.

## 0.2.0 (2027-01-01)

- A machine can have a `label` and a `description` in `machines.toml`. The API gives both, so a dashboard can show new machines without a list of its own. Older versions refuse a `machines.toml` that has them: update first.
- A machine whose connection keeps dropping is passed over for a while. Jobs went straight back to it and were lost again. The second drop within an hour counts, and each further one makes the rest longer, from 5 to 15 minutes. A job that may run nowhere else waits as long before it starts again. `cfleet api status` gives the reason as `unstable` in `waiting_for`.
- A job's `attempt` counts the times it started. Turns in which a machine didn't answer or held the job back counted too, so a waiting job could reach more than a hundred.
- A caller that is killed leaves the copy of its inputs in the state directory. The next job deletes it. These copies stayed forever before. Those of older versions, named `.tmp`, go after two days.
- Any tool can say who runs a job: `--who <name>` for `run`, `mac` and `here`, as `queue` had, or `CFLEET_WHO` in the environment for all of them. `cfleet status --threads` shows it and the API gives it as `submitted_by`. Only the sessions of one tool were recognised before.

## 0.1.2 (2027-01-01)

- On a Mac, a job's CPU time includes the simulators it uses. macOS runs them outside the job, so they counted as nothing, and too many such jobs could start on one Mac. cfleet finds them by the device identifier in the job's commands, such as `xcodebuild -destination id=...`; one that is only named (`name=iPhone 17`) is still left out. Their memory isn't counted.
- Older records of jobs that may draw no longer say how many cores such a job needs. Until it has run again, it counts as 4 cores.

## 0.1.1 (2027-01-01)

- `max_cache_gb` counts what folders take on the disk. It counted the length of sparse files, such as those of Xcode's compile cache, and so deleted folders that were still in use.
- A job no longer ends when nobody reads the output of cfleet any more, as with `cfleet run ... 2>&1 | head -1`.
- `skip` takes the wildcards `*` and `?`, as in `skip = ["build-*"]`. They matched nothing before.

## 0.1.0 (2027-01-01)

The first public version.

- Run commands on Linux and macOS machines over SSH, with one queue, thread budgets, owner reservations and a record of every job.
- `cfleet add` checks a machine and adds it. `cfleet doctor` checks all of them and says how to fix what fails.
- A read-only API for dashboards and agents: `cfleet api` prints its documents, `cfleet serve` offers them over HTTP, with events and Prometheus metrics.
- `cfleet guide` prints instructions for agents.
- `mirrors` keeps lanes in readable folders of your choice on a machine.
- `project_file` reads project settings kept under another name. `errors.jsonl` records what went wrong in cfleet itself.
- Release archives for Linux on x86-64 and Arm64 and for macOS on Apple silicon, each with the builds for the others. Intel Macs are not supported.
