---
name: cfleet
description: Run builds, tests and other heavy commands across the user's own machines with `cfleet`, and set it up. Use when a project has a cfleet.toml, when the user mentions cfleet, or when they ask to add a machine to it.
---

If `cfleet` isn't installed, or there is no `~/.config/cfleet/machines.toml` or `cfleet.toml` yet, follow `cfleet guide setup`. Don't set it up unasked. When something fails that worked before, run `cfleet doctor --json` first: each failed check has its `fix`.

Otherwise use it only where the user has configured it for the project. Read the project's instructions and inspect `cfleet.toml` before sending files. Preserve the user's existing machine and resource restrictions.

- Start with `cfleet where run <lane> '<command>' --json`. This predicts admission from coordinator state, and `finish` is when the job would be done on each machine, in seconds from now. Check the actual job with `cfleet status --json`.
- Use `cfleet run <lane> '<command>'` for portable work and `cfleet mac <lane> '<command>'` for work requiring macOS. Use different lanes for independent jobs, and the same lane to go on with one: it returns to the machine that has its build when there is room. Provide `{threads}` to the build tool. Put results in `out/`.
- Say who you are with `--who <name>`, or set `CFLEET_WHO` once, so that others see whose job it is. Use the name of the tool or session, without private details.
- Use `cfleet here -t 2 -- <program> <args>` for an operation tied to the local directory. If the owner stops it, report the interruption and respect the reservation.
- `cfleet` learns which machine is fastest for each kind of work and goes by that, so don't pin to a machine because it is fast. Keep pinning for a real constraint such as a hardware comparison. Pass both `--on` and `--why`. Do not pass a machine choice down to every contributor when a project preference would suffice.
- With explicit user instruction, reserve a machine using `mine` or set a project preference with `avoid`. Choose a duration matching the request. Check the affected jobs and notify the user about work that cannot restart elsewhere. Use `free` only when the owner says the machine is available.
- If results cannot be fetched, inspect `cfleet ledger --jobs --ends --json` and retry with `cfleet fetch <lane>` before considering another run. Check the recorded outcome even when the command returned a familiar exit code.
- When a job failed and its output is gone, try `cfleet failed` and `cfleet failed <id>`. They show the end of it if the user has turned that on. Don't turn it on unasked, and don't pass the output on without checking it for secrets.
- A job counts as passed when its command exits with 0. End a script with the exit code of the test it ran, not with an `echo`, and give one that may hang a `--limit <seconds>`.
- Exit 249 with "OUT OF MEMORY" means the job reached the machine's memory limit for one job. Do not repeat the same call. Use fewer workers or smaller pieces, or `--memory <GB>` when the job is known to need more.
- For a dashboard, monitoring, or questions about load, memory, disk, connections or power, use `cfleet api status`: it asks every machine and prints one JSON document. `cfleet api openapi.json` describes each field, and `cfleet api` lists the rest. For something that stays open, build on `cfleet serve` and read `/api/v1/events`, rather than running commands or `ssh` in a loop. Ask before you make it reachable from other machines.
- Use `--allowed` only for a job the owner explicitly permitted on a reserved machine. Record their reason without secrets. A new reservation cancels that exception. The priority flag `--owner` does not grant permission.
