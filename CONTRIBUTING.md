# Contributing

Bug reports and small fixes are welcome. Open an issue before a large change, so that nobody works for nothing. Report security problems privately, as [SECURITY.md](SECURITY.md) says.

A useful bug report has `cfleet --version`, the systems on both sides, the command, its output, and `cfleet doctor`. Remove host names and paths you don't want public.

## Build and test

You need a current stable Rust with rustfmt and Clippy, Git, OpenSSH, rsync and tar.

```sh
cargo build --locked
scripts/test                 # formatting, lints and every test, on this machine alone
scripts/test-ssh             # Linux: a round trip through a real sshd, without opening a port
```

The tests use throwaway folders and a stand-in for SSH. They never read your own `~/.config/cfleet`. To try a build by hand, set `CFLEET_HOME` to an empty folder outside the project.

A build from source can use other machines of its own platform. For another platform, build the same revision there and copy it to `$CFLEET_HOME/workers/<os>-<arch>/cfleet`.

## Pull requests

- Add a test that fails without the change.
- Keep every message to the user specific: what happened, and what to do.
- Update the [reference](docs/configuration.md), the [agent guides](skills/cfleet) and [CHANGELOG.md](CHANGELOG.md) when commands or settings change.
- New dependencies need a reason and a permissive licence.

## Release

1. Set the version in `Cargo.toml` and date the section in `CHANGELOG.md`.
2. Start the release workflow by hand on that commit. It drafts nothing without a tag, and finds what only another system's checks see.
3. Push a tag such as `v0.2.0`. The release workflow tests and builds each platform on its own system, and drafts a release with checksums and provenance.
4. Install from the draft, check it, and publish it.

Without GitHub's runners: `scripts/build` on Linux and on a Mac, collect `target/dist`, then `scripts/package`.
