# Editor and CLI workflow

Use the [native editor](native-editor.md) to edit scenes. Run the following commands in a project
or add `--project <dir>` before or after the command. Use `nara <command> --help` for its options.

## Review a project

```powershell
nara inspect project --json
nara check --all --message-format short
nara check --fix --dry-run
nara explain nara.assets.missing_sidecar
nara find shader-abi --limit 4
```

`check` collects independent diagnostics. Narrow its scope with `--assets`, `--scenes`, `--shaders`,
`--ui` or `--schemas`. Preview reports still fail while errors remain. Run `nara check --fix` to
create missing sidecars for unambiguous sources. It leaves existing metadata and source files alone.
Choose an explicit importer for unclaimed CSV and PO files. Use `nara asset probe <path> --json`
for a read-only worker report. A resource breach preserves partial facts and exits with code 3.

## Launch and verify

Only pass `--trusted` after reviewing a project. This permits commands to build and execute its code.

```powershell
nara run --source --trusted
nara build cook --trusted
nara capture --offline --out preview.png --json
nara verify perf --max-entities 250
nara verify gameplay --trusted --log replay.json
nara verify budget --budget-report budget.json --strict
nara verify replay compare expected.json actual.json
```

`nara build` defaults to cook. Use `nara build export` for packaging and `nara build ui` for a
standalone Fret bundle. `nara build codegen --check` reports whether the project helper is ready.
The offline capture domain is `preview_helper`. A request with `--session <id>` reports `live_game`
and fails if the capture server is unavailable.

For games with the development runtime hook, run `nara session start --trusted --mode offscreen`
in a foreground terminal. From another terminal, use `nara session status`, `nara session pause`,
`nara session step --ticks 1`, `nara session resume` and `nara session stop`. Read recent events with
`nara session events --since 0 --limit 20 --channel lifecycle`. Unsupported operations report an error.

## CI output

`nara check --deny-warnings --max-diagnostics 20 --message-format json-lines` emits one record per
diagnostic and a final summary with `ok`, `exit_code` and `suppressed_count`. The limit affects display
only. Use `--json` for one object. Human diagnostics support `--color auto|always|never` and respect
`NO_COLOR` in auto mode. Use `-q` to reduce chatter or `-v` for project context. Exit codes are 0 for
success, 1 for domain failures or denied warnings, 2 for invalid arguments and 3 for trust, resource
or infrastructure errors. Start the JSON-RPC service with `nara mcp serve`.
