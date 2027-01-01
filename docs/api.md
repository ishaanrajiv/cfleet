# API

Read-only JSON about your machines and jobs, to build dashboards on or to give to agents. It has no page of its own: point an agent at it and ask for the dashboard you want.

> Build a dashboard for cfleet. Run `cfleet api openapi.json` for the fields. Read `http://127.0.0.1:7373/api/v1/status` for the first view and `/api/v1/events` for updates.

There are two ways to read it, with the same documents:

```sh
cfleet api status            # one look, no server. Asks every machine, which takes a second or a few
cfleet serve                 # over HTTP, on http://127.0.0.1:7373/api/v1, until you stop it
```

Jobs never depend on `cfleet serve`. It can stop and start at any time.

## What there is

| Below `/api/v1` | |
| --- | --- |
| `/status` | Everything about now: machines, jobs, reservations. Start here |
| `/machines`, `/machines/{name}` | The machines alone |
| `/jobs?machine=&project=&state=` | What runs and waits, what each job uses, why it waits, and when it should start or end |
| `/history?hours=&machine=&project=&limit=` | Runs that ended, newest first |
| `/usage?hours=&machine=&project=` | Totals per machine, project, outcome and hour |
| `/samples?minutes=&machine=` | Recent readings of each machine, for line charts. Only `cfleet serve` has them |
| `/events` | Updates as they happen. Only `cfleet serve` has them |
| `/openapi.json` | Every field, with its meaning |

`/metrics` has the current readings for Prometheus, and `/healthz` says that the server runs.

For each machine:

- **Name:** the one commands take, and the `label` and `description` you gave it in [`machines.toml`](configuration.md#machines), so a page needs no list of its own
- **Connection:** connected, offline, disabled or not asked yet. SSH or local, direct or through a VPN, the round trip, when it was last seen, and what is wrong with how to fix it
- **Load:** cores in use, load averages, memory, swap, disk space and traffic, network traffic, graphics
- **Hardware and system:** CPU model and cores, memory, operating system and version, architecture, Wi-Fi or Ethernet, when it started
- **Power and heat:** mains or battery, charge, time left, lid, temperature or thermal pressure
- **Queue:** threads and places in use, who waits, whether it takes jobs now, and if not, why

Not every system tells everything. macOS gives no CPU temperature without root, and Linux doesn't say whether somebody is at the keyboard. **`null` means unknown, never zero.** While a machine is offline its readings are `null`, and what it is made of stays.

Names carry their unit (`_bytes`, `_seconds`, `_percent`). Times are UTC. New fields can appear at any time, so ignore the ones you don't know. A change that would break readers gets a new path, `/api/v2`.

## Do I have to poll?

Not the machines. `cfleet serve` asks each one itself, once for all clients, and answers from what it knows. Reading `/status` more often than every 10 seconds gives new facts about jobs, but costs the machines nothing.

- **Pages that stay open:** use `/events`. You get a `status` event at once and whenever something changes, and `job_ended` when a run ends.
- **Everything else:** read `/status` when you need it, or every 10 to 30 seconds.

It asks only while somebody looks: until 90 seconds after the last request, or as long as `/events` is open. Then the first request waits for new readings, up to 4 seconds. Machines are asked every 10 seconds (`--every` changes that), over one SSH session that stays open. One on battery is asked once a minute, without a session in between. One that doesn't answer is tried again after 30 seconds, then less often, up to every 5 minutes.

For charts without gaps, use `--always`, which keeps a day of readings in memory. For longer, let Prometheus or Telegraf collect `/metrics`.

```js
const events = new EventSource("/fleet/events"); // your own server passes it on, see below
events.addEventListener("status", (e) => draw(JSON.parse(e.data)));
events.addEventListener("job_ended", (e) => add(JSON.parse(e.data)));
```

## From a page or another machine

By default only programs on this machine can reach it. Pages of other sites can't read it, and that includes a dashboard on another port.

**Best:** let the dashboard's own server fetch it and pass it on. Then the browser needs no access and no token.

Otherwise:

```sh
cfleet serve --allow-origin https://dash.example.com     # this page may read it from the browser
cfleet serve --allow-host fleet.example.com              # behind a reverse proxy on this machine, under this name
cfleet serve --listen 0.0.0.0:7373                       # other machines and containers, with a token
```

On any address but this machine's own, every request except `/healthz` needs the header `Authorization: Bearer <token>`. The token is in `~/.config/cfleet/api-token`, which the first start creates. `--token-file` names another file, and also asks for a token on this machine. A browser's `EventSource` can't send that header, so use `fetch` or your own server for `/events`. The connection isn't encrypted. [SECURITY.md](../SECURITY.md) says what the API gives out.

Errors are `{"error": {"code": "...", "message": "..."}}` with a fitting HTTP status. `cfleet api` prints the same and exits with 1.

## Keep it running

On Linux with systemd, put this in `~/.config/systemd/user/cfleet-api.service`, then run `systemctl --user enable --now cfleet-api`:

```ini
[Service]
ExecStart=%h/.local/bin/cfleet serve
Restart=on-failure

[Install]
WantedBy=default.target
```

It needs the SSH access you use for `cfleet`. A key that is only in your session's `ssh-agent` isn't there for a service, unless you pass `SSH_AUTH_SOCK` on.

If one machine is the `coordinator` for others, run it there.
