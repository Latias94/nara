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


class CoreDependencyTests(unittest.TestCase):
    def test_headless_physics_profiles_require_their_simulation_packages(self):
        profiles = (
            (check_boundaries.check_headless_physics_2d, {"nara_physics2d"}),
            (check_boundaries.check_headless_3d_simulation,
             {"nara_physics3d", "nara_gameplay_3d", "nara_world_3d"}),
        )
        for check, required in profiles:
            for missing in sorted(required):
                with self.subTest(missing=missing):
                    graph = {"nara", "nara_core"} | (required - {missing})
                    with patch.object(check_boundaries, "packages", return_value=graph):
                        with self.assertRaisesRegex(SystemExit, rf"is missing required packages: {missing}$"):
                            check()

    def test_rejects_shipping_dependencies_in_every_profile(self):
        for profile in ("headless", "2d", "3d", "full-2d", "full-3d"):
            for forbidden in ("tempfile", "nara_dev_protocol", "nara_editor_ipc"):
                with self.subTest(profile=profile, forbidden=forbidden):
                    def graph(*args, edges):
                        if args == ("-p", "nara", "--no-default-features", "--features", profile, "--target", "all"):
                            self.assertEqual(edges, "normal,build")
                            return {"nara", "nara_core", forbidden}
                        return set()

                    with patch.object(check_boundaries, "packages", side_effect=graph):
                        with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                            check_boundaries.check_core_dependency_boundaries()

    def test_rejects_inverted_edges_with_all_features_on_all_targets(self):
        for owner, forbidden in (
            ("nara_reflect", "nara_asset"),
            ("nara_scene", "nara_content"),
            ("nara_scene", "nara_save"),
        ):
            with self.subTest(owner=owner, forbidden=forbidden):
                def graph(*args, edges):
                    if args == ("-p", owner, "--all-features", "--target", "all"):
                        expected_edges = "normal,build,dev" if owner == "nara_reflect" else "normal,build"
                        self.assertEqual(edges, expected_edges)
                        return {owner, "nara_core", forbidden}
                    return set()

                with patch.object(check_boundaries, "packages", side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_core_dependency_boundaries()

    def test_play_requires_the_protocol_package_and_the_window_feature(self):
        with patch.object(check_boundaries, "resolved_features") as graph:
            graph.return_value = {"nara_dev_protocol": set(), "nara_window": {"supervised-play"}}
            check_boundaries.check_play_features(development=True)
            with self.assertRaisesRegex(SystemExit, "Unexpected Play feature graph"):
                check_boundaries.check_play_features()
            for package in ("nara_dev_protocol", "nara_window"):
                with self.subTest(missing=package):
                    complete = graph.return_value
                    graph.return_value = {name: features for name, features in complete.items() if name != package}
                    with self.assertRaisesRegex(SystemExit, "Unexpected Play feature graph"):
                        check_boundaries.check_play_features(development=True)
                    graph.return_value = complete


class Dev3dFeatureTests(unittest.TestCase):
    def test_manifest_declares_the_dev_aliases_outside_shipping_profiles(self):
        with Path("Cargo.toml").open("rb") as manifest:
            features = check_boundaries.tomllib.load(manifest)["features"]
        self.assertEqual(features["dev-2d"], [
            "desktop-winit", "render-2d", "physics-2d", "nav-2d", "audio-device", "gamepad",
            "scene-cooked", "content", "replay", "presentation-ui", "asset-image-import", "shader-wesl",
            "gpu-timestamps", "debug-hud", "save",
        ])
        self.assertEqual(features["dev-3d"], [
            "desktop-winit", "world-3d", "physics-3d", "nav-bake", "audio-device", "gamepad",
            "scene-cooked", "content", "replay", "presentation-ui", "asset-image-import", "shader-wesl",
            "gpu-timestamps", "debug-hud", "save",
        ])
        check_boundaries.check_shipping_profile_features(features)

    def test_rejects_direct_and_transitive_inclusions_in_each_shipping_profile(self):
        for dev_profile in ("dev-2d", "dev-3d"):
            for profile in ("default", "headless", "2d", "3d", "full-2d", "full-3d"):
                for feature in (dev_profile, "alias"):
                    with self.subTest(dev_profile=dev_profile, profile=profile, feature=feature):
                        features = {
                            profile: [feature],
                            "alias": ["nested"],
                            "nested": [dev_profile],
                            dev_profile: [],
                        }
                        with self.assertRaisesRegex(SystemExit, rf"Shipping profile {profile} enables {dev_profile}$"):
                            check_boundaries.check_shipping_profile_features(features)

    def test_ignores_dependency_features_and_unreachable_aliases(self):
        check_boundaries.check_shipping_profile_features({
            "headless": ["dep:dev-2d", "dep:dev-3d", "dependency/dev-3d", "dependency?/dev-2d"],
            "tools": ["dev-2d", "dev-3d"],
            "dev-2d": [],
            "dev-3d": [],
        })


class HeadlessPhysics2dGraphTests(unittest.TestCase):
    def test_checks_runtime_and_build_dependencies_on_all_targets(self):
        with patch.object(check_boundaries, "packages", return_value={"nara", "rapier2d", "nara_physics2d"}) as graph:
            check_boundaries.check_headless_physics_2d()
        graph.assert_called_once_with(
            "-p", "nara", "--no-default-features", "--features", "headless,physics-2d",
            "--target", "all", edges="normal,build",
        )

    def test_rejects_gpu_window_renderer_and_input_dependencies(self):
        for package in ("wgpu", "winit", "nara_render_2d", "nara_window", "nara_input"):
            with self.subTest(package=package):
                with patch.object(check_boundaries, "packages", return_value={"nara", "nara_physics2d", package}):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {package}$"):
                        check_boundaries.check_headless_physics_2d()


class Dev2dGraphTests(unittest.TestCase):
    runtime = {
        "nara": "dev-2d",
        "nara_render_2d": "sprite-render",
        "nara_physics2d": "",
        "nara_nav": "",
        "nara_audio": "device",
        "nara_input": "gamepad,replay",
        "nara_scene": "runtime",
        "nara_save": "",
        "nara_asset": "image-import",
        "nara_ui": "debug-hud,wgpu",
        "nara_render_core": "debug-draw,gpu-timestamps,wgpu",
        "nara_window": "winit",
        "wesl": "",
    }

    @staticmethod
    def tree(runtime):
        return "\n".join(f"{name} v0.1.0|{features} (*)" for name, features in runtime.items())

    def test_requests_all_targets_for_bans_and_normal_edges_for_runtime(self):
        with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()) as packages, \
                patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(self.runtime)) as tree:
            check_boundaries.check_dev_2d()
        options = ("-p", "nara", "--no-default-features", "--features", "dev-2d")
        packages.assert_called_once_with(*options, "--target", "all", edges="normal,build")
        tree.assert_called_once_with(
            ["cargo", "tree", "--locked", "--color=never", "--edges", "normal",
             "--prefix", "none", "--format", "{p}|{f}", *options],
            text=True,
        )


class Dev3dGraphTests(unittest.TestCase):
    runtime = {
        "nara": "dev-3d",
        "nara_world_3d": "",
        "nara_physics3d": "",
        "nara_nav": "nav-bake",
        "nara_audio": "device",
        "nara_input": "gamepad,replay",
        "nara_scene": "runtime",
        "nara_save": "",
        "nara_asset": "image-import",
        "nara_ui": "debug-hud,wgpu",
        "nara_render_core": "debug-draw,gpu-timestamps,wgpu",
        "nara_window": "winit",
        "wesl": "",
    }

    @staticmethod
    def tree(runtime):
        return "\n".join(f"{name} v0.1.0|{features} (*)" for name, features in runtime.items())

    def test_requests_all_targets_for_bans_and_normal_edges_for_runtime(self):
        with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()) as packages, \
                patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(self.runtime)) as tree:
            check_boundaries.check_dev_3d()
        options = ("-p", "nara", "--no-default-features", "--features", "dev-3d")
        packages.assert_called_once_with(*options, "--target", "all", edges="normal,build")
        tree.assert_called_once_with(
            ["cargo", "tree", "--locked", "--color=never", "--edges", "normal",
             "--prefix", "none", "--format", "{p}|{f}", *options],
            text=True,
        )

    def test_rejects_authoring_packages_in_the_dev_graph(self):
        for package in (
            "nara_editor", "nara_editor_core", "nara_editor_viewport", "nara_project",
            "dockspace", "baozi", "nara_import_baozi", "fret-host",
        ):
            with self.subTest(package=package):
                with patch.object(check_boundaries, "packages", return_value=self.runtime.keys() | {package}):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {package}$"):
                        check_boundaries.check_dev_3d()

    def test_requires_each_package_on_normal_edges(self):
        for package in self.runtime.keys() - {"nara"}:
            with self.subTest(package=package):
                runtime = dict(self.runtime)
                del runtime[package]
                with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()), \
                        patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(runtime)):
                    with self.assertRaisesRegex(SystemExit, rf"is missing runtime packages: {package}$"):
                        check_boundaries.check_dev_3d()

    def test_requires_each_dev_feature_on_its_dependency(self):
        for package, feature in (
            ("nara_ui", "debug-hud"),
            ("nara_render_core", "gpu-timestamps"),
            ("nara_render_core", "debug-draw"),
            ("nara_window", "winit"),
        ):
            with self.subTest(package=package, feature=feature):
                runtime = dict(self.runtime)
                runtime[package] = ",".join(name for name in runtime[package].split(",") if name != feature)
                runtime["nara"] += f",{feature}"
                with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()), \
                        patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(runtime)):
                    with self.assertRaisesRegex(SystemExit, rf"is missing runtime features: {package}/{feature}$"):
                        check_boundaries.check_dev_3d()
