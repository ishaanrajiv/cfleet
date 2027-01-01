<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/logo/mark-dark.svg">
  <img src="docs/logo/mark-light.svg" width="96" alt="The cfleet logo: a boat whose sail is a stack of servers, the top one lit">
</picture>

# cfleet

**Run builds, tests and other commands across your own machines.** Say it *sea fleet*. The C is for compute.

You have a desktop, a laptop and a Mac in the corner. `cfleet` gives them one queue. It picks a machine with room, sends the project, runs the command, and brings back the output, exit code and results.

A *lane*, like `tests` below, is your copy of the project on that machine. It keeps its build files, so the next run is quick.

```sh
cfleet run tests 'cargo test'      # wherever there is room
cfleet mac app 'swift build'       # on a Mac
cfleet mine laptop                 # you need the laptop: no new jobs there for 2 hours
```

- **Nothing to install on the other machines.** They need SSH and rsync. Nothing keeps running there.
- **It keeps out of your way.** Jobs stay within a machine's threads, wait while a laptop is on battery, and leave when you want the machine back.
- **Made for coding agents too.** Many agents can share the queue. Commands print JSON with `--json`, errors say how to fix them, and `cfleet guide` explains it all.

It runs on Linux (x86-64 and Arm64) and on Macs with Apple silicon. It is young: read [what has been tested](docs/testing.md) before you rely on it.

## Set it up

**With an agent**, paste this:

> Set up cfleet for me from https://github.com/ishaanrajiv/cfleet. Install it, run `cfleet guide setup` and follow it.

**By hand**, on the machine you work on:

```sh
# 1. Install into ~/.local, without root
curl -fsSL https://raw.githubusercontent.com/ishaanrajiv/cfleet/main/install.sh | sh
#    "command not found" afterwards? Add the line it prints to your shell's startup file.

# 2. List this machine, then each other one by its SSH name
cfleet init
cfleet add build-box              # a laptop on battery? See below

# 3. Check everything
cfleet doctor

# 4. In a project
cd my-project
cfleet init --project             # writes cfleet.toml
#    in it, list what must stay here:  skip = ["private"]
cfleet stage hello /tmp/look      # copies what a job would be sent, so you can check it
cfleet run hello --on build-box --why "first job" 'uname -a'
```

**Before the first job:** the whole project folder is sent, including files that git ignores. Names that look like secrets are left out. Put everything else that must stay under `skip`. A job runs with your account's rights on the other machine. [SECURITY.md](SECURITY.md) has the rest.

`cfleet add` takes whatever works after `ssh`. It looks at the machine first and says what to fix. `--dry-run` changes nothing. Login must work without a password prompt: `ssh-copy-id build-box` sets that up. A Mac also needs *System Settings > General > Sharing > Remote Login*.

To read the installer first, download [install.sh](install.sh). To build from source, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Use it

| You want to | Command |
| --- | --- |
| Run a command on any machine | `cfleet run <lane> '<command>'` |
| Run it on a Mac | `cfleet mac <lane> '<command>'` |
| Run it here, in this folder, when there is room | `cfleet here -- <program> <arguments>` |
| See where it would go, and how long it would wait | `cfleet where run <lane> '<command>'` |
| See what runs and waits | `cfleet status` |
| Have a machine for yourself | `cfleet mine <machine>`, then `--off` to give it back |
| See what ran, and where | `cfleet ledger` |
| See why a job failed, once you [turn it on](docs/configuration.md#failed-jobs) | `cfleet failed` |
| Build a dashboard on it | `cfleet serve`, see [the API](docs/api.md) |

Name a lane after the task. Use different lanes for jobs that should run at the same time.

- `{threads}` in a command becomes the number of threads the job got: `cfleet run tests 'cargo test -j {threads}'`.
- Files that a job writes to `out/` come back to `out/<lane>/`.
- Other **Linux** machines take only the commands you allow, because jobs need their tools there. In `cfleet.toml`, `linux = '^cargo '` allows everything that starts with `cargo`, and `linux = '.'` allows all.
- A job can be stopped and start again elsewhere. Don't use it for work that must happen once, such as a release.

### Laptops and machines you use yourself

A machine on battery starts no jobs until it is plugged in. `--on-battery` starts one anyway. To set rules for a machine, add them, with the name `cfleet add` gave it, to `~/.config/cfleet/machines.toml`:

```toml
[machine.laptop.limits]
battery_ok = true          # battery doesn't matter
qos = "background"         # on a Mac: go easy while I use it
```

## More

- [Reference](docs/configuration.md): every setting, resource limits, owner rules, versions and rollback
- [API](docs/api.md): machines, load, connections and jobs as JSON, for dashboards and agents
- [Security and privacy](SECURITY.md)
- [Contributing](CONTRIBUTING.md) and [changes](CHANGELOG.md)
- [What has been tested](docs/testing.md)

MIT licensed.
