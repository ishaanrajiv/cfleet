# What has been tested

`scripts/test` runs everything that one machine can check: unit tests, and tests that drive the real program with throwaway folders and a stand-in for SSH. They cover queueing and thread budgets, files in both directions, owner reservations, lost connections, cancellation, limits, setup and installation. Every document of the API is checked against its description.

These were also tried on real systems, last on 2026-12-31:

| | Tests | Real jobs from another machine |
| --- | --- | --- |
| Linux, x86-64 | yes | yes, over SSH on the same host |
| macOS 27, Apple silicon | yes | yes, from Linux, with Apple's own rsync |
| Linux, Arm64 | the program starts, under emulation | no |
| macOS, Intel | builds only | no |

On the Mac this included results and exit codes, builds that notice edits, cancelling, taking the machine back, a dropped connection, waiting for the charger, and giving way while its owner is active. On Linux it included a job that reached its memory limit under a real systemd.

Not tried on a real machine yet:

- a Mac that goes to sleep or closes its lid during a job, or runs hot
- NVIDIA cards
- a network that stays down for long, or a full disk
- more than a handful of machines

What to expect from the design:

- A job that changes something outside its folder may do so twice if the connection is lost at the wrong moment. Use it for repeatable work.
- Thread budgets are kept by the queue. A job that ignores its number can use more, except on Linux with `systemd_scope`.
- Everything runs with your account's rights. See [SECURITY.md](../SECURITY.md).
