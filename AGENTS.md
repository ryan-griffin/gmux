# Working on Gmux

## Principles

- Performance, memory usage, and rendering quality are top priorities. Strive for the optimal implementation. Measure changes that affect performance or memory usage.
- Consider all affected parts when making a change: UI, CLI and socket API, daemon, terminal engine,
  rendering, saved state, etc.
- Keep code clean and maintainable. Do not preserve complexity just because it already exists. Work towards the best solution even if refactors are required.
- Tests should earn their place. Protect meaningful behavior and catch regressions. Avoid duplicate coverage and trivial tests.
- For UI changes, consult the [GNOME HIG](https://developer.gnome.org/hig/) and existing app conventions.
- Gmux is pre-alpha. Do not maintain backwards compatibility unless explicitly requested.
- Keep docs focused on current behavior and usage, and the README useful to
  users. Leave out progress journals and debugging transcripts.

## Testing

- Check with `python3 scripts/check.py --changed`, which runs the Rust checks and the smoke suites your changes
  affect. Add `--native` for UI changes. Use `--only <suites>` while iterating, and no selection for a full run.
- It prints one line per passing step, and full output and a rerun command for each failure. Logs are in
  `artifacts/check/`. After fixing Rust code, rerun without `--skip-build`.
- Run the app with `./scripts/run.sh --isolated`. Plain `run.sh`, and `gmux` inside a Gmux pane, act on the user's live session.
- See and drive the UI with `scripts/desktop.py`: `start`, `inspect`, `click`, `type`, `key`, `screenshot`, `exec gmux …`, `stop`. It runs this checkout on a private, invisible desktop; see [Testing](docs/testing.md#drive-gmux-on-a-private-desktop).
