# Changes

Versions follow [semantic versioning](https://semver.org). Before 1.0, a minor version may change commands or settings, and says so here.

Use builds of one version on all sides. `cfleet` sends its own build to the other machines, so updating the coordinator is enough.

## Unreleased

- A machine can have a `label` and a `description` in `machines.toml`. The API gives both, so a dashboard can show new machines without a list of its own. Older versions refuse a `machines.toml` that has them: update first.
