# V1 release checklist

V1 is the daemonless Rust CLI for Linux and macOS. Keep the implementation private and isolated until the following gates have evidence. A passing local test does not authorize a cutover. Any rollout is a separate operation.

## Covered by isolated tests

- Local initialization, non-overwrite, here execution and thread allocation.
- Queue priority, exclusive execution, abandoned waiters and local cancellation.
- Capability filters, job classes, project pins, environment restrictions and reasoned overrides.
- Project-scoped avoidance, clearing conflicting preferences, owner deadlines, early handoff, release and restart.
- Git overlays, changed results, newer local outputs, fetch recovery, path checks and common credential filters.
- Remote upload caching, offline fallback before execution and ordinary exits 250 and 255.
- Linux OpenSSH round trip with ephemeral keys over pipes. The test exercises real SSH and rsync on one host. It does not establish multi-host parity.

## Required before migration

- [ ] Run equivalent behavior tests against the reference implementation using fictional inventories and disposable queues. Compare scheduling decisions, exit codes, environment contracts, ledger data and machine-readable output. Resolve or document every difference.
- [ ] Exercise Linux and macOS on both supported architectures with independent test accounts. Test the same builds that will ship, including mixed-platform bootstrap, toolchain paths and rollback.
- [ ] Finish worker-local coordination and recovery. Test simultaneous submissions, coordinator death, transfer interruption, sleep, reconnect, partition, orphaned descendants, stuck transfers and stale reservations. Confirm deadlines during disconnect, release while waiting and no overlapping replacement attempts.
- [ ] Validate CPU and GPU limits under contention, battery, lid, thermal and memory pressure, foreground activity, game pauses, idle thresholds and owner overrides. Linux affinity is currently a width limit. macOS currently has admission accounting only.
- [ ] Cover low-level queue calls, quick inspection, priority and away modes, warm mirrors, cache seeding and shared assets. Verify multi-checkout and large-project staging performance, retention and pruning.
- [ ] Finish status estimates, wait and transfer accounting, peak memory, owner reporting, agent instructions and compatibility tests for existing integrations. Make any installation of optional skills explicit.
- [ ] Run full failure-injection and sustained workload tests. Record results, platform, revision and unresolved regressions here. Keep production inventories, job logs and machine names out of the repository.

## Public release

- [ ] Review dependency licenses, choose the project license and add its text. Publishing is disabled while this is pending.
- [ ] Review security boundaries, configuration migration, private reporting, package names and command collisions. Scan the full candidate history and release artifacts for private data.
- [ ] Verify reproducible installation, version selection, upgrade, rollback and removal. Publish checksums and test a clean install using the staged release artifacts.
- [ ] Get explicit approval to change repository visibility and separate approval for any existing deployment changes.

## V2 scope

- **Resident workers.** Keep SSH available. Evaluate an opt-in persistent worker with live capacity changes and reconnectable jobs. Benchmark against the V1 baseline before choosing the protocol.
- **Native Windows.** Support native worker and coordinator processes without a Linux compatibility layer. Cover Windows process trees, file locking, quoting, ACLs, power signals, GPU activity, installation and service lifecycle. Running a Linux binary under WSL does not qualify as native support.
