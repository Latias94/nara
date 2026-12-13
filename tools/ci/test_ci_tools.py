import contextlib
from io import StringIO
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools.ci import check_wasm_budget
from tools.ci.cargo_commands import CargoCatalog, parse_command
from tools.ci.check_doc_commands import check_documents, fenced_commands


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
[features]
desktop = []
''')
        self.write("src/lib.rs", "")
        self.write("examples/hello.rs", "fn main() {}")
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

    def test_shell_fences_and_line_continuations(self):
        text = '\n'.join([
            'cargo check --example ignored',
            '```sh',
            '$ cargo run --example hello \\',
            '  --features "desktop automation" # note',
            '```',
            '~~~powershell',
            'PS> cargo +1.100.0 check `',
            '  --manifest-path standalone\\Cargo.toml --features=web',
            '~~~',
        ])
        commands = list(fenced_commands(text))
        self.assertEqual([command[0] for command in commands], [3, 7])
        self.assertEqual(parse_command(commands[0][1]).features, ["desktop", "automation"])
        self.assertEqual(parse_command(commands[1][1], powershell=True).options["manifests"],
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
        ):
            with self.subTest(command=command):
                catalog.validate(parse_command(command))

    def test_documents_report_each_invalid_selector_at_the_starting_line(self):
        self.make_repository()
        self.write("README.md", "cargo check --example not_scanned\n```sh\ncargo check --example nowhere\n```\n")
        self.write("AGENTS.md", "```powershell\ncargo check -p incorrect\n```\n")
        self.write("docs/guides/configure.md", '''```sh
cargo check --features missing
cargo run --manifest-path nowhere/Cargo.toml
cargo run -p tool --example hello
cargo run --manifest-path standalone/Cargo.toml --features web --bin game -- --features user-value
```
''')
        count, errors = check_documents(self.root)
        self.assertEqual(count, 6)
        self.assertEqual(len(errors), 5)
        for error, expected in zip(errors, (
            "README.md:3: unknown Cargo example",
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
