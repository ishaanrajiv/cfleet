# Set up cfleet

For an agent that sets it up for a person. Each step can be repeated safely. `--json` gives results to parse. Exit code 0 means the step worked. When something fails, the output has a `fix`: do that and run the step again.

## Ask the person first

Ask once, before you start:

1. Which machines may be used, by their SSH names? `grep -i '^host ' ~/.ssh/config` shows candidates. Suggest, never assume: a work or shared machine needs a clear yes.
2. Is it their own account there? Jobs can do whatever it can. That is fine for commands they would run there themselves.
3. Should any of them be used only lightly, or not while they are at it?
4. Which project comes first, and does it hold anything that must not leave this machine?

Never do these yourself. Say what is needed and let the person do it:

- accept an unknown or changed SSH host key, or turn host key checking off
- create, copy or unlock SSH keys, or type passwords
- change system settings or install packages on another machine, unless they said yes to that one

## Steps

1. **Install** on the machine the person works on: `curl -fsSL https://raw.githubusercontent.com/ishaanrajiv/cfleet/main/install.sh | sh`. If `cfleet --version` isn't found afterwards, `~/.local/bin` is missing from PATH. Ask before editing their shell's startup file. Until then call `~/.local/bin/cfleet`.
2. **List this machine:** `cfleet init`. It refuses if the list exists. That is fine: keep it and go on.
3. **Add each approved machine:** `cfleet add <ssh-name> --dry-run --json` shows what it found and would write. Without `--dry-run` it puts one program into `~/.cache/cfleet` there and writes the entry. `--name` sets a shorter name, `--threads` a smaller share.
4. **Check:** `cfleet doctor --json`. `ok` must be true. Tell the person about checks with the state `note`, such as a laptop on battery.
5. **Set up the project,** in its root: `cfleet init --project`. Then:
   - Check what would be sent. First put what must stay under `skip`. Then `cfleet stage hello <new folder outside the project> --json` lists all files that a job would be sent, including those git ignores. `skip_matches_nothing` must be empty: a misspelled entry keeps nothing back. Delete the folder afterwards. Do this before the first job.
   - Set `linux` to the commands that other Linux machines may take, if there are any. Without it they get no jobs.
   - Make sure git ignores `/out/`.
   - In a public repository, ask whether `cfleet.toml` should be committed. It has no machine names unless you use `[only]`.
6. **Prove it** on each machine: `cfleet run hello --on <name> --why "setup check" 'uname -a'`. If `doctor` noted that it is on battery and the person wants it now, add `--on-battery`. Otherwise the job waits for the charger. Then run a real command of the project, such as its tests. A tool that is missing there is a matter of that machine: report it.
7. **Tell the person** which machines work, what each may take, what is skipped, and these two: `cfleet mine <machine>` keeps jobs off a machine, `cfleet status` shows what runs.

To make this known to later sessions, offer to add a line to the project's agent instructions: "Heavy commands go through `cfleet`. Read `cfleet guide` first."

## Settings a person may want

In `~/.config/cfleet/machines.toml`, under `[machine.<name>.limits]`. Run `cfleet doctor` after an edit.

| They say | Set |
| --- | --- |
| "Go easy while I use the Mac" | `qos = "background"` |
| "Battery is fine" | `battery_ok = true` |
| "Never on battery, not even if asked" | `mains_only = true` |
| "Don't fill the disk" | `min_disk_gb = 30`, `max_cache_gb = 40` |
| "No job may eat all the memory" (Linux with systemd) | `systemd_scope = true`, `job_memory_gb = 8` |
| "Only small things on this one" | `threads` and `slots` lower, in `[machine.<name>]` itself |
| "It is often off" | `leaves = true` in `[machine.<name>]`: jobs start again elsewhere, so only for repeatable work |

To look up later why a job failed, put `failed_output_kb = 16` at the top of the file, above the machines. It keeps the end of what failed jobs print, secrets included, so ask first.

Everything else is in the reference: https://github.com/ishaanrajiv/cfleet/blob/main/docs/configuration.md

## Undo

`cfleet install --uninstall` removes the command. Settings and records stay in `~/.config/cfleet`, and caches in `~/.cache/cfleet` on each machine. Ask before deleting them.
