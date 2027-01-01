# Security and privacy

`cfleet` is for a single trusted coordinator, trusted projects and trusted worker accounts. Jobs execute arbitrary commands with the account's privileges. A worker can read its input and influence the output you receive. The scheduler, filters and resource limits provide no sandbox. Do not send untrusted pull requests, privileged credentials or secrets to a worker.

## Before enabling SSH

- A job can do whatever the account it runs in can do. Your own account is fine for commands you would also type there yourself. Use a separate, unprivileged one on a machine that holds things a job must not reach. Turn agent forwarding off. Verify host keys separately and configure a noninteractive SSH alias. Keep a separate worker account per pool. Multiple coordinators cannot safely share the same remote cache.
- Check the contents of a stage before sending it. The default working-tree snapshot includes untracked and ignored files. Exclude private directories with `skip` and keep them out of explicit lane paths and `--also` arguments, which override that list. Exclusion warnings can expose path names on stderr. Common build, Git and output folders are omitted. The filename filters in [src/files.rs](src/files.rs) cover common dotfiles, private keys and certificates. They do not inspect file contents. `allow_private` in a manifest sends the named paths despite the filters. Review it as you would any other request to share a secret.
- The project manifest is itself an input. Worker accounts retain pause commands by project name and evaluate them for other jobs. Restrict project configuration to trusted authors. Environment values supplied to a job reach its worker. Avoid secrets in arguments, labels, manifests, pin reasons and environment overrides. Local commands inherit the caller's environment.
- Avoid side effects such as publishing or signing in restartable jobs. A connection failure can leave an unknown result. Inspect the worker before repeating a command whose completion is uncertain.

## The API

`cfleet serve` only reads, and only while you run it. It gives out machine names, their state and load, project and lane names, labels, reasons, and who submitted a job. It leaves out commands, output, files, environment values and network addresses. What it says about a failed connection can repeat a line from `ssh`, with the name or address you connect by.

By default it listens on this machine alone, where every local account can reach it. `--token-file` asks for a token there, too. On any other address it always does, and creates one in `api-token` in the state directory. The connection isn't encrypted: across a network you don't trust, put it behind a VPN or a proxy with TLS. Pages from other sites can't read it, unless you name their origin with `--allow-origin`.

## Stored information

The coordinator keeps copies of project inputs under `blobs/` for up to 14 days after their last use. It also stores the inventory, reservations, live job metadata, local mirrors, result receipts and a JSON Lines ledger below its state directory. Records include project, lane, worker, optional thread ID, reason, timing, outcome and fingerprints. They omit raw shell commands and environment values by default. A caller-supplied label can still contain private text. With `failed_output_kb` set, which it isn't by default, it also keeps the end of what failed jobs printed, unfiltered, under `failed/`: the newest 200, for up to 14 days. Leave it off if your jobs may print secrets. The API doesn't give this output. The active ledger is compacted at 32 MiB by retaining roughly the latest half. Keep the directory private. Redact diagnostic output before sharing.

Workers retain binaries, mirrors and uncollected results below `~/.cache/cfleet`. Successful collection triggers cleanup of that result copy. Configured disk limits can evict inactive managed mirrors. A later job on the same worker removes abandoned uploads after a day and uncollected results after a week. On the coordinator, the next job removes the input copies of callers that were killed. Ledger entries, binaries and unconfirmed attempts can remain indefinitely. An opted-in shared asset directory must contain only files you intend to distribute. Owner permissions and the `--allowed` reason are declarations by trusted callers. They provide no independent proof of identity. After stopping all work and recovering outstanding outputs, remove only the dedicated state and worker cache directories you created for this pool.

Please report suspected vulnerabilities privately, through *Security > Report a vulnerability* on GitHub. Do not include credentials, private logs or unredacted inventories in public reports.
