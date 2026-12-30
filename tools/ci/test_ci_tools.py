import contextlib
from io import StringIO
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools.ci import check_wasm_budget
from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command
from tools.ci.check_doc_commands import check_documents, documented_commands, validate_nara


class CiToolsTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def write(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data, encoding="utf-8")
        return path

    def make_repository(self):
        self.write("Cargo.toml", '''[workspace]
members = ["crates/tool"]
exclude = ["standalone"]
[package]
name = "engine"
version = "0.1.0"
edition = "2021"
[dependencies]
support = { package = "tool", path = "crates/tool", optional = true }
[features]
desktop = []
dev = ["desktop", "dep:support", "support?/diagnostics"]
[[test]]
name = "runtime"
required-features = ["desktop", "support/diagnostics"]
[[bench]]
name = "timing"
required-features = ["desktop"]
''')
        self.write("src/lib.rs", "")
        self.write("examples/hello.rs", "fn main() {}")
        self.write("tests/runtime.rs", "")
        self.write("benches/timing.rs", "")
        self.write("crates/tool/Cargo.toml", '''[package]
name = "tool"
version = "0.1.0"
edition = "2021"
[features]
diagnostics = []
''')
        self.write("crates/tool/src/main.rs", "fn main() {}")
        self.write("crates/tool/examples/inspect.rs", "fn main() {}")
        self.write("standalone/Cargo.toml", '''[workspace]
[package]
name = "game"
version = "0.1.0"
edition = "2021"
[features]
web = []
''')
        self.write("standalone/src/main.rs", "fn main() {}")

    def test_shell_lines_fences_and_line_continuations(self):
        text = '\n'.join([
            'RUST_LOG=debug CARGO_TARGET_DIR="build output" cargo test --test runtime --all-features',
            '```sh',
            '$ cargo run --example hello \\',
            '  --features "desktop automation" # note',
            '```',
            '~~~powershell',
            'PS> cargo +1.100.0 check `',
            '  --manifest-path standalone\\Cargo.toml --features=web',
            '~~~',
        ])
        commands = list(documented_commands(text))
        self.assertEqual([command[0] for command in commands], [1, 3, 7])
        self.assertEqual(parse_command(commands[0][1]).options["tests"], ["runtime"])
        self.assertEqual(parse_command(commands[1][1]).features, ["desktop", "automation"])
        self.assertEqual(parse_command(commands[2][1], powershell=True).options["manifests"],
                         ["standalone\\Cargo.toml"])

    def test_selectors_support_short_and_long_flags_and_ignore_runtime_arguments(self):
        command = parse_command("cargo +1.100.0 run -ptool --example=inspect -Fdiagnostics -- --example other -p ignored")
        self.assertEqual(command.options["packages"], ["tool"])
        self.assertEqual(command.options["examples"], ["inspect"])
        self.assertEqual(command.features, ["diagnostics"])
        with self.assertRaisesRegex(ValueError, "--features requires a value"):
            parse_command("cargo check --features --locked")

    def test_uses_cargo_package_and_manifest_selection(self):
        self.make_repository()
        catalog = CargoCatalog(self.root)
        for command in (
            "cargo run --example hello --features desktop",
            "cargo run --package=tool --example inspect --features diagnostics",
            "cargo check --manifest-path standalone/Cargo.toml --features web --bin game",
            "cargo install --path crates/tool --bin tool",
            "cargo check --workspace --features tool/diagnostics",
            "CARGO_LOG=debug cargo +1.100.0 test --test runtime --features desktop,support/diagnostics",
            "cargo nextest run --test=runtime --no-default-features --all-features",
            "cargo test --test runtime --features engine/dev,support?/diagnostics",
            "cargo bench --bench timing --features desktop",
        ):
            with self.subTest(command=command):
                catalog.validate(parse_command(command))

    def test_rejects_missing_dependency_and_target_features(self):
        self.make_repository()
        catalog = CargoCatalog(self.root)
        for command, diagnostic in (
            ("cargo test --test runtime --features desktop,support?/diagnostics", "missing required features support/diagnostics"),
            ("cargo test --test runtime --features desktop,support/missing", "unknown Cargo feature"),
            ("cargo check --features tool/diagnostics", "unknown Cargo feature"),
            ("cargo bench --bench timing", "missing required features desktop"),
            ("cargo test --test missing --all-features", "unknown Cargo test"),
        ):
            with self.subTest(command=command), self.assertRaisesRegex(ValueError, diagnostic):
                catalog.validate(parse_command(command))

    def test_old_showcase_commands_fail_required_features_check(self):
        catalog = CargoCatalog(REPO)
        for command, diagnostic in (
            ('cargo run --locked --example render_foundry --features "desktop-winit,world-3d,presentation-ui,gpu-timestamps,debug-hud"', 'missing required features.*camera-rig-3d'),
            ('cargo run --locked --example toon_shrine --features "desktop-winit,render-3d,presentation-ui,gpu-timestamps,debug-hud"', 'missing required features.*camera-rig-3d'),
            ('cargo run --locked --example render_foundry --features "desktop-winit,camera-rig-3d,presentation-ui,gpu-timestamps,debug-hud"', 'missing required features.*world-3d'),
            ('cargo run --locked --example toon_shrine --features desktop,dev-3d', "unknown Cargo feature 'desktop'"),
        ):
            with self.subTest(command=command), self.assertRaisesRegex(ValueError, diagnostic):
                catalog.validate(parse_command(command))

    def test_clap_schema_validates_commands_without_executing_them(self):
        for command in ("-p game build", "help capture scene --json", "verify static --scene main",
                        "capture scene -o frame.png --timeout 500ms",
                        "capture scene -o x.png --compare ref.png --max-channel-diff 1", "run --trusted -- --custom",
                        "session events --channel runtime --channel shader", "ui compile a.fret -o b.fretb",
                        "asset apply logo.png --settings file.ron", "completions powershell"):
            with self.subTest(command=command):
                validate_nara(command.split())
        for command in ("check --scope scenes --fix", "capture scene -o x.png --timeout 5",
                        "capture scene -o x.png --compare ref.png", "capture scene -o x.png --channel-tolerance 1",
                        "session events --channel first", "asset apply a --target-height 0",
                        "asset apply a --target-height NaN", "verify budget --helper h --budget-report b",
                        "build cook", "build export", "verify replay compare a b", "cook", "check .",
                        "check --scope old", "check --bogus", "capture scene", "session cancel",
                        "help capture live", "ui compile --out x", "asset apply logo.png", "new game",
                        "--json check --format short", "check --dry-run", "run --source --cooked",
                        "replay compare a", "replay run --log", "run --supervised", "asset sprite-slice a --cols 2"):
            with self.subTest(command=command), self.assertRaises(ValueError):
                validate_nara(command.split())

    def test_each_nara_document_form_is_checked(self):
        self.make_repository()
        self.write("src/bin/nara.rs", "fn main() {}")
        self.write("README.md", "Try `nara play`.\nnara capture scene\ncargo run --bin nara -- build cook\n")
        self.write("AGENTS.md", "")
        _, errors = check_documents(self.root)
        self.assertEqual(len(errors), 3)
        self.write("README.md", "Try `cargo run -p nara_cli -- build cook` or `nara-shot shot`.\nnara-shot scene -o x.png\n")
        with patch.object(CargoCatalog, "validate"):
            self.assertEqual(len(check_documents(self.root)[1]), 3)
        self.assertTrue(any("unexpected nara argument 'cook'" in error for error in errors), errors)
        self.write("README.md", "cargo run --bin nara -- -pgame run -Fsource --trusted -- --custom\n")
        self.assertEqual(check_documents(self.root), (1, []))

    def test_documents_report_each_invalid_selector_at_the_starting_line(self):
        self.make_repository()
        self.write("README.md", "RUST_LOG=debug cargo check --example nowhere\n```sh\ncargo check --example hello\n```\n")
        self.write("AGENTS.md", "```powershell\ncargo check -p incorrect\n```\n")
        self.write("docs/guides/configure.md", '''```sh
cargo check --features missing
cargo run --manifest-path nowhere/Cargo.toml
cargo run -p tool --example hello
cargo run --manifest-path standalone/Cargo.toml --features web --bin game -- --features user-value
```
''')
        count, errors = check_documents(self.root)
        self.assertEqual(count, 7)
        self.assertEqual(len(errors), 5)
        for error, expected in zip(errors, (
            "README.md:1: unknown Cargo example",
            "AGENTS.md:2: unknown Cargo package",
            "docs/guides/configure.md:2: unknown Cargo feature",
            "docs/guides/configure.md:3: Cargo manifest does not exist",
            "docs/guides/configure.md:4: unknown Cargo example",
        )):
            self.assertIn(expected, error)

    def test_each_project_accepts_exact_budget_and_reports_to_step_summary(self):
        summary = self.root / "summary.md"
        summary.write_text("Previous step\n", encoding="utf-8")
        for project, budgets in check_wasm_budget.BUDGETS.items():
            for name, budget in zip(check_wasm_budget.FILES, budgets):
                with (self.root / name).open("wb") as file:
                    file.truncate(budget)
            out = StringIO()
            argv = ["check_wasm_budget.py", project, str(self.root), "--wasm-opt-version", "wasm-opt version 130"]
            with patch.object(sys, "argv", argv), patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)):
                with contextlib.redirect_stdout(out):
                    self.assertEqual(check_wasm_budget.main(), 0)
            self.assertEqual(out.getvalue().count("| Pass |"), 3)
            self.assertIn("Optimizer version `wasm-opt version 130`", out.getvalue())
        self.assertTrue(summary.read_text(encoding="utf-8").startswith("Previous step\n"))

    def test_wasm_check_fails_for_missing_empty_and_oversized_variants(self):
        raw, brotli, _ = check_wasm_budget.FILES
        (self.root / raw).touch()
        with (self.root / brotli).open("wb") as file:
            file.truncate(check_wasm_budget.BUDGETS["reference-game"][1] + 1)
        out = StringIO()
        argv = ["check_wasm_budget.py", "reference-game", str(self.root)]
        with patch.object(sys, "argv", argv), patch.dict(os.environ, GITHUB_STEP_SUMMARY=""):
            with contextlib.redirect_stdout(out):
                self.assertEqual(check_wasm_budget.main(), 1)
        for diagnostic in ("Empty file", "Over budget by 1 bytes", "Missing file"):
            self.assertIn(diagnostic, out.getvalue())


if __name__ == "__main__":
    unittest.main()
