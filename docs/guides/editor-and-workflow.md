# Editor and CLI workflow

Use the [native editor](native-editor.md) to edit scenes. Run the following commands in a project
or add `--project <dir>` before or after the command. Use `nara help check` to see the check options.

## Review a project

```powershell
nara inspect project --json
nara check --scope all --format short
nara check --fix --dry-run
nara explain nara.assets.missing_sidecar
nara find shader-abi --limit 4
```

`check` collects independent diagnostics. Use `--scope` with `assets`, `scenes`, `shaders`,
`ui` or `schemas`. Preview reports still fail while errors remain. Run `nara check --fix` to
create missing sidecars for unambiguous sources. It leaves existing metadata and source files alone.
Choose an explicit importer for unclaimed CSV and PO files. Use `nara asset probe <path> --json`
for a read-only worker report. A resource breach preserves partial facts and exits with code 3.

## Launch and verify

Only pass `--trusted` after reviewing a project. This permits commands to build and execute its code.

```powershell
nara run --source --trusted
nara build --trusted
nara capture scene --out preview.png --json
nara verify perf --max-entities 250
nara verify gameplay --trusted --log replay.json
nara verify budget --budget-report budget.json --strict
nara replay compare expected.json actual.json
```

`nara build` cooks assets. Use `nara export --trusted` for packaging and
`nara ui compile hud.fret -o hud.fretb` for a standalone Fret bundle.
`nara codegen --check` checks the generated project files.

## Paths and capture

`-p` overrides `NARA_PROJECT_ROOT`. Asset and scene selectors, the default archive and the default
export directory resolve in that project. Explicit outputs, helpers, logs, comparison inputs and UI
compilation files resolve from the calling directory. MCP resolves paths from its bound project.

```powershell
nara capture ui hud.fret -o hud.png --detail summary
nara capture diff preview.png golden.png -o diff.png --timeout 1m30s
nara capture budget --frames 60 --profile-out frames.json
nara asset schema-refresh --trusted
nara clean --dry-run --json
```

For games with the development runtime hook, run `nara session start --trusted --mode offscreen`
in a foreground terminal. From another terminal, use `nara session status`, `nara session pause`,
`nara session step --ticks 1`, `nara session resume` and `nara session stop`. Read recent events with
`nara session events --since 0 --limit 20 --channel lifecycle`. Unsupported operations report an error.

## CI output

`nara check --deny-warnings --max-diagnostics 20 --format json-lines` emits one record per
diagnostic and a final summary with `ok`, `exit_code` and `suppressed_count`. The limit affects display
only. Use `--json` for one object. Human diagnostics support `--color auto|always|never` and respect
`NO_COLOR` in auto mode. Use `-q` to reduce chatter or `-v` for project context. Exit codes are 0 for
success, 1 for domain failures or denied warnings, 2 for invalid arguments and 3 for trust, resource
or infrastructure errors. Start the JSON-RPC service with `nara mcp serve`.

Machine reports for edits preserve their command-specific fields. The `receipt` records the
outcome, whether the change was applied, uncertainty, recovery and retry status, transaction ID
and suggested next command. Check `outcome_unknown` and `needs_recovery` before retrying.
