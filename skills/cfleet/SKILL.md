---
name: cfleet
description: Submit trusted, restartable jobs to a configured Compute Fleet pool and inspect placement or results.
---

Use only when the user has configured Compute Fleet for the project. Read the project's instructions and inspect `cfleet.toml` before sending files. Preserve the user's existing machine and resource restrictions.

- Start with `cfleet where run <lane> '<command>' --json`. This predicts admission from coordinator state. Check the actual job with `cfleet status --json`.
- Use `cfleet run <lane> '<command>'` for portable work and `cfleet mac <lane> '<command>'` for work requiring macOS. Use different lanes for independent jobs. Provide `{threads}` to the build tool. Put results in `out/`.
- Use `cfleet here -t 2 -- <program> <args>` for an operation tied to the local directory. If the owner stops it, report the interruption and respect the reservation.
- Keep pinning for a real constraint such as a hardware comparison. Pass both `--on` and `--why`. Do not pass a machine choice down to every contributor when a project preference would suffice.
- With explicit user instruction, reserve a machine using `mine` or set a project preference with `avoid`. Choose a duration matching the request. Check the affected jobs and notify the user about work that cannot restart elsewhere. Use `free` only when the owner says the machine is available.
- If results cannot be fetched, inspect `cfleet ledger --jobs --ends --json` and retry with `cfleet fetch <lane>` before considering another run. Check the recorded outcome even when the command returned a familiar exit code.
- Exit 249 with "OUT OF MEMORY" means the job reached the machine's memory limit for one job. Do not repeat the same call. Use fewer workers or smaller pieces, or `--memory <GB>` when the job is known to need more.
- Use `--allowed` only for a job the owner explicitly permitted on a reserved machine. Record their reason without secrets. A new reservation cancels that exception. The priority flag `--owner` does not grant permission.
