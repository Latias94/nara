import re
import unittest
from pathlib import Path
from unittest.mock import patch

from ci import check_boundaries


PIN = "67a3b7a0eb0f47df4bad62a210c814cd2853d947"
GIT_SOURCE = "git+https://github.com/Latias94/fret"
PINNED_SOURCE = f"{GIT_SOURCE}?rev={PIN}#{PIN}"


class FretLockfileTests(unittest.TestCase):
    def assert_rejects_source(self, path, source):
        load = check_boundaries.tomllib.load

        def load_with_extra_package(stream):
            lockfile = load(stream)
            if Path(stream.name) == Path(path):
                package = {"name": "fret-regression", "version": "0.2.0"}
                if source is not None:
                    package["source"] = source
                lockfile["package"].append(package)
            return lockfile

        with patch.object(check_boundaries.tomllib, "load", side_effect=load_with_extra_package):
            with self.assertRaisesRegex(SystemExit, rf"{re.escape(path)} resolves fret-regression"):
                check_boundaries.check_locked_versions()

    def test_current_lockfiles_use_exact_fret_pin(self):
        self.assertEqual(check_boundaries.FRET_SOURCE, PINNED_SOURCE)
        check_boundaries.check_locked_versions()

    def test_each_active_lockfile_rejects_a_second_fret_revision(self):
        other = "1" * 40
        source = f"{GIT_SOURCE}?rev={PIN}#{other}"
        for path in check_boundaries.LOCKFILES:
            with self.subTest(path=path):
                self.assert_rejects_source(path, source)

    def test_rejects_other_fret_sources_and_non_exact_git_selectors(self):
        for source in (
            None,
            "registry+https://github.com/rust-lang/crates.io-index",
            PINNED_SOURCE.replace("Latias94", "other"),
            f"{GIT_SOURCE}?rev={PIN[:7]}#{PIN}",
            f"{GIT_SOURCE}?branch=main#{PIN}",
        ):
            with self.subTest(source=source):
                self.assert_rejects_source("Cargo.lock", source)


class FretAuthoringTests(unittest.TestCase):
    def test_requests_all_targets_with_only_fret_authoring(self):
        with patch.object(check_boundaries.subprocess, "check_output", return_value="nara_ui v0.1.0\nfret-data v0.2.0\n") as tree:
            check_boundaries.check_fret_authoring()
        tree.assert_called_once_with(
            ["cargo", "tree", "--locked", "--color=never", "--edges", "normal,build",
             "--prefix", "none", "-p", "nara_ui", "--no-default-features", "--features",
             "fret-authoring", "--target", "all"],
            text=True,
        )

    def test_rejects_gpu_and_window_packages_from_all_targets(self):
        for package in ("wgpu", "winit"):
            with self.subTest(package=package):
                with patch.object(check_boundaries.subprocess, "check_output", return_value=f"{package} v1.0.0\n"):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {package}$"):
                        check_boundaries.check_fret_authoring()
