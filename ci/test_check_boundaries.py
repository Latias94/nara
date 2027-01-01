import json
import re
import subprocess
import tempfile
import unittest
from contextlib import ExitStack, redirect_stdout
from io import StringIO
from pathlib import Path
from unittest.mock import call, patch

if __package__:
    from ci import check_boundaries
else:
    import check_boundaries


PIN = "7eb91f49bbf98addbf021f1fbd59576350a8bd33"
GIT_SOURCE = "git+https://github.com/fret-ui/fret"
PINNED_SOURCE = f"{GIT_SOURCE}?rev={PIN}#{PIN}"


class GridMapBridgeBoundaryTests(unittest.TestCase):
    def test_adapter_and_profile_bans(self):
        bridge = "nara_gridmap_3d_bridge"
        graphs = {
            (bridge, "render"): {"nara_gridmap_3d", "nara_render_data", "nara_render_data_3d"},
            (bridge, "physics,nara_physics3d/baryx"): {"nara_gridmap_3d", "nara_physics3d", "baryx-3d"},
            (bridge, "nav"): {"nara_gridmap_3d", "nara_nav"},
            ("nara", "gridmap-3d"): {bridge},
        }
        for package, features, forbidden in (
            (bridge, "render", ("wgpu", "winit", "nara_render_3d")),
            (bridge, "physics,nara_physics3d/baryx", ("rapier3d",)),
            (bridge, "nav", ("nara_nav_bake", "rerecast", "spade", "hodox-grid")),
            ("nara", "gridmap-3d", ("nara_physics3d", "nara_nav")),
            ("nara", "2d", (bridge,)), ("nara", "full-2d", (bridge,)),
            ("nara", "headless", (bridge,)), ("nara_cook", "2d", (bridge,)),
        ):
            for bad in forbidden:
                def packages(*args, edges):
                    key = args[1], args[args.index("--features") + 1]
                    return graphs.get(key, set()) | ({bad} if key == (package, features) else set())

                with self.subTest(package=package, features=features, bad=bad), patch.object(
                    check_boundaries, "packages", side_effect=packages,
                ), self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {bad}$"):
                    check_boundaries.check_gridmap_3d_bridge_boundaries()


class Wave113DependencyBoundaryTests(unittest.TestCase):
    def test_normal_and_build_edges_only(self):
        for owner, bad in {
            "nara_window": ["nara_ui"], "nara_audio": ["wgpu", "winit", "nara_net", "fret-core"],
            "nara_input": ["nara_dev_protocol", "nara_render_core", "nara_audio", "nara_save"],
            "nara_cook": ["nara_dev_runtime"], "nara_dev_runtime": ["wgpu", "winit"],
        }.items():
            for package in bad:
                def graph(flag, name, *args, edges):
                    self.assertEqual((flag, args, edges), ("-p", ("--all-features", "--target", "all"), "normal,build"))
                    return {package} if name == owner else set()
                with self.subTest(owner=owner, package=package), patch.object(check_boundaries, "packages", graph):
                    with self.assertRaisesRegex(SystemExit, package):
                        check_boundaries.check_wave113_dependencies()

    def test_cook_protocol_and_audio_dev_deps(self):
        def graph(flag, name, *args, edges):
            if name == "nara_cook":
                return {"nara_dev_protocol"}
            return {"winit"} if name == "nara_audio" and "dev" in edges else set()
        with patch.object(check_boundaries, "packages", graph):
            check_boundaries.check_wave113_dependencies()


class Wave113LifecycleBoundaryTests(unittest.TestCase):
    def test_shipping_graph_mutations(self):
        for profile in ("headless", "2d", "3d", "full-2d", "full-3d", "desktop", "web"):
            for name in ("nara_dev_protocol", "nara_dev_runtime"):
                with self.assertRaises(SystemExit):
                    check_boundaries.check_play_graph({name: set()}, ("--features", profile))
            for feature in ("dev-agent", "supervised-play", "dev-runtime", "ui-inspect"):
                with self.assertRaises(SystemExit):
                    check_boundaries.check_play_graph({"nara": {feature}}, ("--features", profile))

    def test_native_full_profiles_exclude_browser_bindings(self):
        for profile in ("full-2d", "full-3d"):
            bans = re.compile(check_boundaries.shipping_profile_bans(())[profile])
            with patch.object(check_boundaries, "resolved_features", return_value={"web-sys": set()}):
                with self.assertRaisesRegex(SystemExit, "web-sys"):
                    check_boundaries.check_shipping_profile_selection(profile, bans)

    def test_rtrb_identity(self):
        for path in check_boundaries.LOCKFILES:
            with Path(path).open("rb") as source:
                entries = check_boundaries.tomllib.load(source)["package"]
            check_boundaries.check_registry_identities(path, entries)
            entry = next(e for e in entries if e["name"] == "rtrb")
            for change in ({"version": "0.4.0"}, {"source": "git+file:other"}):
                with self.assertRaisesRegex(SystemExit, "rtrb"):
                    check_boundaries.check_registry_identities(path, [e if e != entry else {**entry, **change} for e in entries])


class Wave113FaultInjectionBoundaryTests(unittest.TestCase):
    def test_fault_ownership(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for file in (*check_boundaries.FAULT_OWNERS, "crates/nara_ui/tests/input.rs"):
                path = root / file
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('register("test.surface_lost");', encoding="utf-8")
            path = root / "crates/nara_ui/src/lib.rs"
            path.parent.mkdir(parents=True)
            path.write_text('register("test.jump"); // "test.audio_resume"', encoding="utf-8")
            check_boundaries.check_fault_registrations(root)
            for fault in check_boundaries.FAULT_ACTIONS:
                path.write_text(f'register(r#"{fault}"#);', encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "reserved lifecycle fault"):
                    check_boundaries.check_fault_registrations(root)


class RetiredMaterialTokenTests(unittest.TestCase):
    def test_retired_symbols_in_sources_fixtures_and_docs(self):
        retired_materials = ("StandardMaterial3d", "Mesh2dMaterial", "Material2dBinding", "SpriteMaterialData",
                 "SpriteMaterialAsset", "SpriteMaterialLoader", "SpriteMaterialBindingAsset",
                 "Material3dShaderLoader", "SHADER_EXTENSIONS", "use NpakEntryKind::{Shader};",
                 "use nara_asset::NpakEntryKind::{Image, Shader as Old};",
                 "use WrongKind::{Image, Material3d};", "Material3dShaderAsset", "PhysicsMaterial2d", "PhysicsMaterial3d", "Material3d",
                 "nara.material", "nara.shader", "nara.shader-wesl", "NpakEntryKind::Material",
                 "NpakEntryKind::Shader", "NpakEntryKind::Material3dShader",
                 "nara.PhysicsMaterial2d", "nara.PhysicsMaterial3d", "WrongKind::Material3d")
        with tempfile.TemporaryDirectory() as tmp:
            for filename in ("lib.rs", "test.ron", "shader.meta", "README.md"):
                path = Path(tmp) / filename
                path.write_text("\n".join(retired_materials), encoding="utf-8")
                with patch.object(check_boundaries.subprocess, "check_output", return_value=filename), self.assertRaises(SystemExit) as caught:
                    check_boundaries.check_retired_material_tokens(tmp)
                self.assertEqual(len(str(caught.exception).splitlines()), len(retired_materials))

    def test_current_symbols_are_allowed(self):
        current = """NpakEntryKind::Material3d Material3dAsset Material3dDescriptor Material3dSource
        ShaderMaterial3d ShaderMaterial2d Mesh2dMaterialExtension Material2dBindingAsset
        nara.material/surface nara.material-2d nara.shader-2d nara.material-3d nara.shader-3d nara.shader-lib"""
        current += """
        use nara_asset::NpakEntryKind::{Image, Material3d, Shader2d};
        use NpakEntryKind::{
            Material3d as MaterialKind, Shader3d,
        };"""
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "lib.rs").write_text(current, encoding="utf-8")
            with patch.object(check_boundaries.subprocess, "check_output", return_value="lib.rs"):
                check_boundaries.check_retired_material_tokens(tmp)


class RetiredCameraTokenTests(unittest.TestCase):
    names = check_boundaries.RETIRED_CAMERA_SYMBOLS + check_boundaries.RETIRED_CAMERA_IDS

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def scan(self, relative, source):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(source if isinstance(source, bytes) else source.encode("utf-8"))
        with patch.object(check_boundaries.subprocess, "check_output", return_value=relative + "\0"):
            check_boundaries.check_retired_camera_tokens(self.root)

    def test_all_retired_tokens_in_all_contexts(self):
        self.assertEqual(len(set(check_boundaries.RETIRED_CAMERA_SYMBOLS)), 47)
        self.assertEqual(len(set(self.names)), 50)
        for path, template in (
            ("src/lib.rs", "type Alias = {};"), ("tests/foo.rs", "pub use old::{} as A;"),
            ("crates/demo/src/lib.rs", "use old::{};"), ("examples/demo.rs", "old::{}::new();"),
            ("src/module.rs", "#[cfg(any())] pub mod {};"), ("reference-game/a.ron", '(id: "nara.{}")'),
            ("reference-game-3d/a.json", '{{"type":"{}"}}'), ("tools/starter.rs.in", "// {}"),
            (".github/workflows/build.yml", "run: {}"), ("ci/test_check_boundaries.py", "# {}"),
            ("README.md", "中{}文"), ("Cargo.toml", '{} = []'),
        ):
            with self.subTest(path=path), self.assertRaises(SystemExit) as caught:
                self.scan(path, "\n".join(template.format(name) for name in self.names))
            self.assertEqual(str(caught.exception).splitlines(), [
                f"{path}:{line} uses retired camera token {name}" for line, name in enumerate(self.names, 1)
            ])

    def test_corrupt_text_is_rejected_even_if_it_looks_binary(self):
        for path in ("src/lib.rs", "tools/starter.rs.in", "tools/untracked.template", ".github/build.yml"):
            for bad, error in ((b"\0", "NUL"), (b"\xff", "invalid UTF-8")):
                with self.subTest(path=path, bad=bad), self.assertRaisesRegex(SystemExit, error):
                    self.scan(path, b"// " + bad + b"\nuse old::" + self.names[0].encode() + b";")
        self.scan("examples/texture.png", b"\x89PNG\r\n\x1a\n\0")

    def test_rig_modules_include_aliases_paths_and_nested_exports(self):
        for name in ("rig2d", "rig3d"):
            for source in (f"pub mod {name};", f"mod {name} {{}}", f"{name}::run();",
                           f"use crate::{name};", f"pub use foo::{name} as alias;",
                           f"pub use foo as {name};", f"pub use foo::{{bar, {name}}};",
                           f"use r#{name}::item;", f"use {name} as alias;"):
                with self.subTest(source=source), self.assertRaisesRegex(SystemExit, "retired camera module"):
                    self.scan("tools/template.rs.in", source)

    def test_rig_local_names_and_unrelated_keys_are_allowed(self):
        self.scan("src/lib.rs", "fn f() { let rig2d = 1; let rig3d = rig2d; }")
        self.scan("tools/input.json", '{"rig2d": 1, "rig3d": 2}')
        self.scan("README.md", "The variables rig2d and rig3d are counters.")

    def test_rejects_legacy_cfg_but_allows_unrelated_feature_text(self):
        feature = "legacy-camera"
        for cfg in (f'#[cfg(feature = "{feature}")]', f'#[cfg_attr(any(feature="{feature}"),test)]',
                    f'cfg!(all(test, feature = r#"{feature}"#))'):
            with self.subTest(cfg=cfg), self.assertRaisesRegex(SystemExit, "retired feature legacy-"):
                self.scan("src/lib.rs", cfg)
        self.scan("src/lib.rs", 'let feature = "legacy-camera";')

    def test_real_git_index_and_untracked_template_exclude_plans(self):
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        for path in ("README.md", "tools/untracked.template", "docs/plans/history.md"):
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("\n".join(self.names), encoding="utf-8")
        subprocess.run(["git", "add", "README.md"], cwd=self.root, check=True)
        with self.assertRaises(SystemExit) as caught:
            check_boundaries.check_retired_camera_tokens(self.root)
        self.assertEqual(len(str(caught.exception).splitlines()), 2 * len(self.names))
        self.assertNotIn("history.md", str(caught.exception))
        for name in self.names:
            self.assertIn(f"uses retired camera token {name}", str(caught.exception))

    def test_only_audited_literal_spans_once(self):
        for path, contexts in check_boundaries.RETIRED_CAMERA_CONTEXTS.items():
            with self.subTest(path=path):
                source = "\n".join(contexts)
                self.scan(path, source)
                for bad in (source + source, '// ' + contexts[0], 'r#"' + contexts[0] + '"#'):
                    with self.assertRaisesRegex(SystemExit, "retired camera token"):
                        self.scan(path, bad)
                with self.assertRaises(SystemExit) as caught:
                    self.scan(path, source + ' // ' + ' '.join(self.names))
                self.assertEqual(len(str(caught.exception).splitlines()), len(self.names))

    def test_definition_cannot_exempt_same_line_payload(self):
        path = "ci/check_boundaries.py"
        source = Path(check_boundaries.__file__).read_text(encoding="utf-8")
        self.scan(path, source)
        extra = self.names[0]
        with self.assertRaisesRegex(SystemExit, "retired camera token"):
            self.scan(path, source.replace(repr(extra), repr(extra) + ', # ' + extra + '\n    ' + repr(extra), 1))

    def test_preserves_distinct_types_and_ascii_identifier_boundaries(self):
        self.scan("docs/guides/cameras.md", """
            CameraCut3d CameraLightingCut3d CameraEntityExclusions3d CameraShading3d CameraGeometry3d
            PortalVisibilityCamera3d ModelCamera3d ModelCameraProjection PointProjection3d
            ViewportCamera2D ViewportCamera3D CameraFramingGuide2d PixelArtPreset2d ParallaxLayer2d
            ViewMapping2d ViewMapping3d FlyCamera3d OrbitCamera3d SpringArm3d SpringArmSweep3d
            AudioListener2d AudioListener3d AudioListenerPoses3d CameraPresentationPoses Camera
            CameraRigPlugin CameraProjection CameraLens LensTrack CameraShake VirtualCamera CameraBrain
        """ + ' '.join('prefix_' + name + '_suffix' for name in self.names))


class CameraBoundaryTests(unittest.TestCase):
    def test_cook_schema_admits_data_and_bridge_but_rejects_runtime(self):
        with patch.object(check_boundaries, "check_dependencies"), patch.object(
            check_boundaries, "resolved_features", return_value={"nara_render_frame": {"camera-data", "camera-bridge"}}
        ) as graph:
            check_boundaries.check_tooling_boundaries()
            for profile in ("schema-2d", "schema-3d"):
                def features(*args):
                    return injected if profile in args else {}

                graph.side_effect = features
                for package in ("nara_render_2d", "nara_render_3d", "nara_window", "nara_input", "wgpu", "winit"):
                    injected = {package: set()}
                    with self.assertRaisesRegex(SystemExit, package):
                        check_boundaries.check_tooling_boundaries()
                injected = {"nara_render_frame": {"runtime"}}
                with self.assertRaisesRegex(SystemExit, "nara_render_frame/runtime"):
                    check_boundaries.check_tooling_boundaries()


class RetiredSpatialTokenTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def check_source(self, path, source):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(source, encoding="utf-8")
        with patch.object(check_boundaries.subprocess, "check_output", return_value=path + "\0"):
            check_boundaries.check_retired_spatial_tokens(self.root)

    def test_rejects_every_retired_symbol_and_component_id(self):
        for symbol in (*check_boundaries.RETIRED_SPATIAL_SYMBOLS, "nara.Transform2d", "nara.Transform3d"):
            with self.subTest(symbol=symbol):
                with self.assertRaisesRegex(SystemExit, "retired spatial token"):
                    self.check_source("src/lib.rs", f"use scene::{symbol};")

    def test_checks_templates_assets_tools_and_active_guides(self):
        for path in (
            "crates/nara_project/src/workflow/template/main.scene.ron",
            "crates/nara_project/src/workflow/template_3d/assets/model.gltf.in",
            "reference-game/assets/main.scene.ron", "reference-game-3d/assets/light.prefab.RON",
            "examples/scene.rs", "tests/integration/example.rs", "tools/webgpu_e2e/fixture.json",
            "tools/nara_shot/camera.rs", "docs/guides/first-2d-game.md",
        ):
            with self.subTest(path=path):
                with self.assertRaisesRegex(SystemExit, "retired spatial token nara.Transform2d"):
                    self.check_source(path, '"nara.Transform2d.translation": (1.0, 2.0)')

    def test_preserves_uv_and_view_callback_types_and_unified_symbols(self):
        self.check_source("src/lib.rs", """
            UvTransform2d ViewEntityTransform2d Transform GlobalTransform SpatialPlugin
            RenderOrder2d GlobalRenderOrder2d OriginExempt CameraPresentationPoses
            MyTransform3d Transform2dExtension
        """)

    def test_retired_protocol_ops_and_schedule_labels(self):
        for name in ("read_transforms2d", "read_transforms3d", "write_transforms2d",
                     "write_transforms3d", "transforms2d", "transforms3d", "set_transform2d",
                     "set_transform3d", "PosePostProcessSet::Propagate", "SpatialSet::AfterFixed",
                     "SpatialSet::PostUpdate", "PosePostProcessSet :: Propagate"):
            with self.subTest(name=name), self.assertRaisesRegex(SystemExit, "retired spatial token"):
                self.check_source("docs/guides/bridge.md", name)
        self.check_source("src/lib.rs", "SpatialFixedSet::Propagate read_transforms_xy write_transforms")

    def test_allows_only_audited_rejection_contexts(self):
        path = "crates/nara_scene/src/cooked/wire.rs"
        rejection = 'let retired = ["nara.Transform2d", "nara.Transform3d"].map(|id| (type_hash(id), id));'
        self.check_source(path, rejection)
        for source in (rejection + rejection, f'let output = r#"{rejection}"#;'):
            with self.assertRaisesRegex(SystemExit, "retired spatial token"):
                self.check_source(path, source)

    def test_retired_track_ids_are_literal_only(self):
        path = "crates/nara_cook/src/delivery/product_validation.rs"
        for context in check_boundaries.RETIRED_SPATIAL_CONTEXTS[path]:
            self.check_source(path, context)
            with self.assertRaisesRegex(SystemExit, "retired spatial token"):
                self.check_source(path, context + ' // nara.Transform2d')

    def test_retired_wire_tags_are_only_allowed_in_the_decoder_rejection(self):
        path = "crates/nara_dev_protocol/src/editor_ipc.rs"
        rejection = """
            for retired_tag in ["set_transform2d", "set_transform3d"] {
                value["op"] = json!(retired_tag);
                assert!(serde_json::from_value::<ProposalOpWire>(value.clone()).is_err());
            }
        """
        self.check_source(path, rejection)
        with self.assertRaisesRegex(SystemExit, "retired spatial token set_transform2d"):
            self.check_source(path, rejection + 'output.push_str("set_transform2d");')

    def test_audited_files_cannot_register_or_emit_retired_ids(self):
        for path in check_boundaries.RETIRED_SPATIAL_CONTEXTS:
            for source in ('use scene::Transform2d;', 'let plugin = Spatial3dPlugin;',
                           'let name = "Transform3d";', '// Transform2d',
                           'let component = ComponentTypeId::new("nara.Transform2d");',
                           '#[schema(id = "nara.Transform3d", version = 1)] struct NewOutput;',
                           'let ids = ["nara.Transform2d", "nara.Transform3d"];',
                           'let default = "nara.Transform2d";', 'output.push_str("nara.Transform3d");',
                           'let input = r#"(component: "nara.Transform2d")"#;'):
                with self.subTest(path=path, source=source), self.assertRaisesRegex(SystemExit, "retired spatial token"):
                    self.check_source(path, source)

    def test_rejection_tests_are_not_a_directory_wide_escape(self):
        with self.assertRaisesRegex(SystemExit, "retired spatial token"):
            self.check_source("tests/integration/other_rejection.rs", '"nara.Transform3d"')

    def test_scan_excludes_historical_wave_documents(self):
        with patch.object(check_boundaries.subprocess, "check_output", return_value="") as listing:
            check_boundaries.check_retired_spatial_tokens(self.root)
        arguments = listing.call_args.args[0]
        self.assertNotIn("docs", arguments)
        self.assertNotIn("docs/plans", arguments)
        self.assertIn("docs/guides", arguments)


class LinkBoundaryTests(unittest.TestCase):
    def test_raw_symlink_checks_are_confined_to_core_and_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path in ("crates/example/src/lib.rs", "crates/nara_core/src/fs.rs",
                         "crates/example/tests/integration.rs", "crates/example/src/tests.rs"):
                with self.subTest(path=path), patch.object(
                    check_boundaries.subprocess, "check_output", return_value=path
                ):
                    file = root / path
                    file.parent.mkdir(parents=True, exist_ok=True)
                    file.write_text("fn check() { metadata.is_symlink(); }", encoding="utf-8")
                    if path == "crates/example/src/lib.rs":
                        with self.assertRaisesRegex(SystemExit, "is_link_at"):
                            check_boundaries.check_rust_sources(root)
                        file.write_text("#[cfg(test)] fn check() { metadata.is_symlink(); }", encoding="utf-8")
                    check_boundaries.check_rust_sources(root)


class GpuDebugAnnotationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.src = self.root / "crates/nara_render_core/src"
        (self.src / "gpu").mkdir(parents=True)

    def test_production_violations(self):
        for code, message in [
            ("device.create_command_encoder( &Default::default() );", "anonymous"),
            ("device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());", "default Command"),
            ("let desc = CommandEncoderDescriptor::default();", "default Command"),
            ('pass.push_debug_group("a.b");', "raw debug group"),
            ("encoder. /* gap */ pop_debug_group();", "raw debug group"),
            ("wgpu::BufferDescriptor { label:\n None, ..other };", "unlabeled"),
            ("RenderPassDescriptor { label: None, ..other };", "unlabeled"),
            ("ctx.encoder.begin_render_pass(&desc);", "raw .encoder pass"),
            ("gpu.encoder().begin_compute_pass(&desc);", "raw .encoder pass"),
            ("begin_color_pass(ctx.encoder, view, \"a\", load);", "raw .encoder passed"),
            ("dispatch_compute(gpu.encoder(), Some(\"a\"), p, g, wg);", "raw .encoder passed"),
        ]:
            with self.subTest(code=code):
                (self.src / "lib.rs").write_text(code, encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, message):
                    check_boundaries.check_gpu_debug_annotations(self.root)

    def test_helpers_comments_and_test_items(self):
        (self.src / "lib.rs").write_text('''
            fn record() {
                encoder_group(encoder, "3d.pass", |_| {});
                ctx.begin_render_pass(&desc);
                gpu.begin_compute_pass(&desc);
                begin_color_pass(ctx, view, "a", load);
                dispatch_compute(gpu, Some("a"), p, g, wg);
                Options { label: None };
                MenuDescriptor { label: None };
                // pass.push_debug_group("ignored");
                // ctx.encoder.begin_render_pass(&desc);
                /* wgpu::BufferDescriptor { label: None } */
                let text = "CommandEncoderDescriptor::default()";
            }
            #[cfg(test)] mod tests { fn test() { pass.pop_debug_group(); ctx.encoder.begin_render_pass(&desc); } }
            #[cfg(all(test, feature = "wgpu"))] mod native_tests;
        ''', encoding="utf-8")
        (self.src / "native_tests.rs").write_text("CommandEncoderDescriptor::default();", encoding="utf-8")
        for name in ("debug.rs", "timing.rs"):
            (self.src / "gpu" / name).write_text("pass.pop_debug_group();", encoding="utf-8")
        (self.src / "gpu" / "descriptor.rs").write_text("self.encoder.begin_render_pass(&desc);", encoding="utf-8")
        check_boundaries.check_gpu_debug_annotations(self.root)


class RustTestRangeTests(unittest.TestCase):
    def test_test_only_members_and_statements_stop_before_production_code(self):
        path = Path("src/lib.rs")
        source = """struct State {
    #[cfg(test)]
    pub(super) counters: Result<usize, Error>,
    visible: bool,
}
fn update(state: State) {
    let State {
        #[cfg(test)]
        counters: _,
        visible,
    } = state;
    #[cfg(test)]
    record((1, 2), ",");
    #[cfg(test)]
    let State { counters, .. } =
        snapshot();
    draw(visible);
}
enum Event {
    #[cfg(test)]
    Wake,
    Ready,
}
"""
        sources = {path: source}
        self.assertEqual(check_boundaries.rust_test_lines(sources), 11)
        self.assertEqual(
            [source[start:end].splitlines()[-1].strip()
             for start, end in check_boundaries.rust_test_ranges(sources)[path]],
            ["pub(super) counters: Result<usize, Error>,", "counters: _,",
             'record((1, 2), ",");', "snapshot();", "Wake,"],
        )

    def test_last_member_without_comma_and_generic_function(self):
        path = Path("src/lib.rs")
        source = """struct State {
    #[cfg(test)]
    counters: usize
}
fn production() {}
#[cfg(test)]
fn inspect<T, U>() where T: Copy, U: Clone {
    check();
}
"""
        self.assertEqual(check_boundaries.rust_test_lines({path: source}), 6)


class PackagingEscapeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nmembers = [".", "crates/*"]\nexclude = ["reference-game", "reference-game-3d"]',
            encoding="utf-8",
        )
        for package in [".", "crates/a", "crates/b"]:
            (self.root / package / "src").mkdir(parents=True)

    def test_local_paths_and_embedded_rust_are_allowed(self):
        (self.root / "crates/a/src/lib.rs").write_text(
            '#[path = "../tests/support.rs"] mod support;\n'
            'include_bytes!("../fixtures/texture.png");\n'
            '// include_str!("../../../outside")\n'
            '/* nested /* comment */ include_bytes!("../../../outside") */\n'
            'const SOURCE: &str = r#"include_str!("../../../outside")"#;', encoding="utf-8")
        check_boundaries.check_packaging_escapes(self.root)

    def test_cross_package_paths_are_rejected(self):
        for package, source in [
            ("crates/a", '#[path = "../../b/src/lib.rs"] mod other;'),
            ("crates/a", 'include_bytes!(\n r"../../../src/texture.png"\n);'),
            ("crates/a", 'include_str!("../../../../outside");'),
            ("crates/a", r'include_str!("\u{2e}\x2e/../b/src/lib.rs");'),
            ("crates/a", 'include_bytes!("../\\\n   ../b/texture.png");'),
            ("crates/a", '#[cfg_attr(unix, path /* comment */ = "../../b/src/unix.rs")] mod platform;'),
            ("crates/a", 'include!("../../b/src/lib.rs");'),
            (".", 'include_str!("../crates/a/src/lib.rs");'),
            (".", 'include_bytes!("../reference-game/asset.png");'),
            (".", 'include_str!("../reference-game-3d/asset.txt");'),
        ]:
            with self.subTest(source=source):
                path = self.root / package / "src/lib.rs"
                path.write_text(source, encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "escapes package"):
                    check_boundaries.check_packaging_escapes(self.root)
                path.unlink()

    def test_manifest_relative_and_generated_includes_are_allowed(self):
        (self.root / "crates/a/src/lib.rs").write_text(
            'include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/texture.png"));\n'
            'include_str!(concat!(env!("CARGO_MANIFEST_DIR",), "/", r"fixtures/text.txt",));\n'
            'include!(concat!(env!("CARGO_MANIFEST_DIR"), "/", "src/generated.rs"));\n'
            'include!(concat!(env!("OUT_DIR"), "/generated.rs"));\n'
            'include_str!(concat!(env!("OUT_DIR"), "/", "generated.txt"));\n',
            encoding="utf-8",
        )
        check_boundaries.check_packaging_escapes(self.root)

    def test_manifest_relative_includes_cannot_leave_the_package(self):
        for macro, suffix in [
            ("include_bytes", '"/../b/texture.png"'),
            ("include_str", '"/", "../../src/text.txt"'),
            ("include", r'r"\..\b\src\lib.rs"'),
        ]:
            with self.subTest(macro=macro):
                (self.root / "crates/a/src/lib.rs").write_text(
                    f'{macro}!(concat!(env!("CARGO_MANIFEST_DIR"), {suffix}));', encoding="utf-8",
                )
                with self.assertRaisesRegex(SystemExit, "escapes package.*CARGO_MANIFEST_DIR"):
                    check_boundaries.check_packaging_escapes(self.root)

    def test_inline_module_paths_use_each_file_kinds_directory_stack(self):
        directory = self.root / "crates/a/src"
        (directory / "nested").mkdir()
        for name, relative, virtual_dir in [
            ("lib.rs", "../../../fixtures/local.rs", directory / "outer/inner"),
            ("main.rs", "../../../fixtures/local.rs", directory / "outer/inner"),
            ("nested/mod.rs", "../../../../fixtures/local.rs", directory / "nested/outer/inner"),
            ("regular.rs", "../../../../fixtures/local.rs", directory / "regular/outer/inner"),
        ]:
            with self.subTest(file=name):
                virtual_dir.mkdir(parents=True, exist_ok=True)
                file = directory / name
                file.write_text(
                    f'mod outer {{ pub(crate) mod inner {{ #[path = "{relative}"] mod local; }} }}',
                    encoding="utf-8",
                )
                check_boundaries.check_packaging_escapes(self.root)
                file.write_text(file.read_text(encoding="utf-8").replace("fixtures/local.rs", "../b/src/lib.rs"),
                                encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, rf"{re.escape(file.name)}:1 escapes package"):
                    check_boundaries.check_packaging_escapes(self.root)
                file.unlink()

    def test_inline_path_override_and_following_sibling_use_their_own_directories(self):
        (self.root / "crates/a/src/custom/inner").mkdir(parents=True, exist_ok=True)
        path = self.root / "crates/a/src/regular.rs"
        path.write_text(
            '#[path = "custom"] mod outer {\n'
            '    mod inner { #[path = "../../../fixtures/local.rs"] mod local; }\n'
            '}\n'
            '#[path = "../fixtures/sibling.rs"] mod sibling;\n',
            encoding="utf-8",
        )
        check_boundaries.check_packaging_escapes(self.root)
        path.write_text(
            path.read_text(encoding="utf-8").replace("../fixtures/sibling.rs", "../../b/src/lib.rs"),
            encoding="utf-8",
        )
        with self.assertRaisesRegex(SystemExit, r"regular.rs:4 escapes package"):
            check_boundaries.check_packaging_escapes(self.root)

    def test_relative_include_in_inline_module_uses_physical_source_directory(self):
        path = self.root / "crates/a/src/regular.rs"
        path.write_text('mod inline { include!("../fixtures/local.rs"); }', encoding="utf-8")
        check_boundaries.check_packaging_escapes(self.root)
        path.write_text('mod inline { include!("../../b/src/lib.rs"); }', encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, r"regular.rs:1 escapes package"):
            check_boundaries.check_packaging_escapes(self.root)

    def test_inline_module_path_rejects_missing_parent_before_dotdot(self):
        support = self.root / "crates/a/tests/support"
        support.mkdir(parents=True, exist_ok=True)
        (support / "gpu.rs").write_text("", encoding="utf-8")
        lib = self.root / "crates/a/src/lib.rs"
        lib.write_text(
            'mod test_support { #[path = "../../tests/support/gpu.rs"] mod gpu; }\n',
            encoding="utf-8",
        )
        with self.assertRaisesRegex(SystemExit, r"lib\.rs:1 traverses missing directory .*test_support"):
            check_boundaries.check_packaging_escapes(self.root)
        lib.write_text(
            '#[path = "../tests/support"] mod test_support { mod gpu; }\n',
            encoding="utf-8",
        )
        check_boundaries.check_packaging_escapes(self.root)

    def test_both_gpu_filters_can_agree_and_still_miss_a_camera_test(self):
        cfg = self.root / ".config/nextest.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        source = Path(".config/nextest.toml").read_text(encoding="utf-8")
        rule = "gpu::sprite_tile::tests::native"
        self.assertEqual(source.count(rule), 2)
        cfg.write_text(source.replace(rule, rule.replace("gpu::", "other::")), encoding="utf-8")
        with self.assertRaises(SystemExit) as caught:
            check_boundaries.check_nextest_gpu_coverage(self.root)
        for group in ("gpu", "gpu-sw"):
            self.assertRegex(str(caught.exception), rf"nara_render_2d .*mesh_pixels_follow_.*'{group}'")

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_nextest_gpu_coverage_rejects_unlisted_package_and_module(self):
        cfg = self.root / ".config/nextest.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(
            '[[profile.default.overrides]]\n'
            'filter = "binary_id(=nara_world_3d::integration) & test(/^(alpha)::/)"\n'
            'test-group = "gpu"\n'
            '[[profile.ci-sw-gpu.overrides]]\n'
            'filter = "binary_id(=nara_world_3d::integration) & test(/^(alpha)::/)"\n'
            'test-group = "gpu-sw"\n',
            encoding="utf-8",
        )
        mod_file = self.root / "crates/nara_world_3d/tests/integration/beta.rs"
        mod_file.parent.mkdir(parents=True, exist_ok=True)
        mod_file.with_name("main.rs").write_text("mod beta;", encoding="utf-8")
        mod_file.write_text('#[ignore = "requires a native WGPU adapter"]\nfn t() {}\n', encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, r"nara_world_3d::integration beta::t .* 'gpu'"):
            check_boundaries.check_nextest_gpu_coverage(self.root)
        cfg.write_text(
            cfg.read_text(encoding="utf-8").replace("alpha", "alpha|beta"),
            encoding="utf-8",
        )
        check_boundaries.check_nextest_gpu_coverage(self.root)
        cfg.write_text(cfg.read_text(encoding="utf-8").replace("alpha|beta", "alpha", 1), encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "gpu and gpu-sw"):
            check_boundaries.check_nextest_gpu_coverage(self.root)

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_gpu_rules_distinguish_siblings_and_reject_cpu_matches(self):
        cfg = self.root / ".config/nextest.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        src = self.root / "crates/demo/src"
        src.mkdir(parents=True, exist_ok=True)
        (src / "lib.rs").write_text('#[path = "suite.rs"] mod gpu;', encoding="utf-8")
        (src / "suite.rs").write_text(
            'mod mixed {\n'
            '#[test] #[ignore = "needs Metal"] fn first() {}\n'
            '#[test] #[ignore = "requires DX12"] fn second() {}\n'
            '#[test] fn pure_cpu() {}\n'
            '}\n', encoding="utf-8",
        )

        def configure(predicate):
            cfg.write_text("".join(
                f'[[profile.{profile}.overrides]]\n'
                f'filter = "binary_id(=demo) & test({predicate})"\n'
                f'test-group = "{group}"\n'
                for profile, group in (("default", "gpu"), ("ci-sw-gpu", "gpu-sw"))
            ), encoding="utf-8")

        configure("=gpu::mixed::first")
        with self.assertRaisesRegex(SystemExit, "gpu::mixed::second missing"):
            check_boundaries.check_nextest_gpu_coverage(self.root)
        configure("/^gpu::/")
        with self.assertRaisesRegex(SystemExit, "pure_cpu .*trapped"):
            check_boundaries.check_nextest_gpu_coverage(self.root)
        configure("/^gpu::mixed::(first|second)$/")
        check_boundaries.check_nextest_gpu_coverage(self.root)

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_gpu_conventions_cover_new_binaries_and_exact_module_segments(self):
        self.gpu_config()
        tests = self.root / "crates/demo/tests"
        native = tests / "future_gpu/main.rs"
        native.parent.mkdir(parents=True)
        gpu = '#[test] #[ignore = "requires Vulkan"] fn pixels() {}'
        native.write_text(gpu, encoding="utf-8")
        mixed = tests / "future_gpu_cpu.rs"
        mixed.write_text(
            f'mod gpu_native {{ {gpu} }} mod outer {{ mod gpu_native {{ {gpu} }} }}'
            'mod other_gpu_native { #[test] fn cpu() {} }'
            'mod gpu_native_extra { #[test] fn cpu() {} } #[test] fn gpu_native() {}',
            encoding="utf-8",
        )
        check_boundaries.check_nextest_gpu_coverage(self.root)
        for file, source, name in (
            (native, "#[test] fn cpu() {}", "future_gpu cpu"),
            (native, '#[test] #[ignore = "slow"] fn slow_cpu() {}', "future_gpu slow_cpu"),
            (mixed, 'mod gpu_native { #[test] fn cpu() {} }', "future_gpu_cpu gpu_native::cpu"),
            (mixed, f'mod other_gpu_native {{ {gpu} }}', "future_gpu_cpu other_gpu_native::pixels"),
        ):
            with self.subTest(name=name):
                previous = file.read_text(encoding="utf-8")
                file.write_text(source, encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, name) as failure:
                    check_boundaries.check_nextest_gpu_coverage(self.root)
                for group in ("gpu", "gpu-sw"):
                    self.assertIn(f"test-group '{group}'", str(failure.exception))
                file.write_text(previous, encoding="utf-8")

    def gpu_config(self):
        cfg = self.root / ".config/nextest.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(Path(".config/nextest.toml").read_text(encoding="utf-8"), encoding="utf-8")
        return cfg

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_gpu_binary_rejects_cpu_test_in_literal_include(self):
        self.gpu_config()
        tests = self.root / "crates/a/tests"
        main = tests / "pixels_gpu/main.rs"
        main.parent.mkdir(parents=True)
        main.write_text('mod nested { include!("../support/shared.rs"); }', encoding="utf-8")
        support = tests / "support"
        support.mkdir()
        (support / "shared.rs").write_text('include!(r"cases.rs");', encoding="utf-8")
        cases = support / "cases.rs"
        cases.write_text('include!("shared.rs"); #[test] #[ignore = "Vulkan"] fn draw() {}', encoding="utf-8")
        self.assertEqual(list(check_boundaries.rust_test_cases(main, "a::pixels_gpu")), [
            ("a::pixels_gpu", "nested::draw", True, True, cases.resolve()),
        ])
        check_boundaries.check_nextest_gpu_coverage(self.root)
        cases.write_text('#[test] fn cpu() {}', encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "a::pixels_gpu nested::cpu .*trapped"):
            check_boundaries.check_nextest_gpu_coverage(self.root)

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_gpu_group_priority_respects_first_assignment_and_inheritance(self):
        cfg = self.gpu_config()
        source = cfg.read_text(encoding="utf-8")
        tests = self.root / "crates/foo/tests"
        tests.mkdir(parents=True)
        (tests / "integration.rs").write_text(
            'mod gpu_native { #[test] #[ignore = "needs Vulkan"] fn draw() {} }', encoding="utf-8",
        )
        for profile in ("default", "ci", "ci-sw-gpu"):
            with self.subTest(profile=profile):
                header = f'[profile.{profile}]'
                rule = (f'\n[[profile.{profile}.overrides]]\n'
                        'filter = "binary_id(=foo::integration)"\ntest-group = "subprocess-tools"\n')
                start = source.index("\n\n", source.index(header))
                cfg.write_text(source[:start] + rule + source[start:], encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, rf"{profile}.*preempt gpu.*foo::integration gpu_native::draw"):
                    check_boundaries.check_nextest_gpu_coverage(self.root)
                if profile != "ci":
                    cfg.write_text(source + rule, encoding="utf-8")
                    check_boundaries.check_nextest_gpu_coverage(self.root)

    @patch.object(check_boundaries, "CAMERA_GPU_TESTS", {})
    def test_ignore_requires_an_explicit_nonempty_reason(self):
        self.gpu_config()
        lib = self.root / "crates/a/src/lib.rs"
        for attribute in ('#[ignore]', '#[ignore = ""]', '#[ignore = r"  "]'):
            with self.subTest(attribute=attribute):
                lib.write_text(f'#[test] {attribute} fn unclassified() {{}}', encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "ignore.*non-empty reason"):
                    check_boundaries.check_nextest_gpu_coverage(self.root)
        lib.write_text('// #[ignore]\n#[test] #[ignore = "slow"] fn slow() {}', encoding="utf-8")
        check_boundaries.check_nextest_gpu_coverage(self.root)

    def test_gpu_rules_cannot_be_platform_restricted(self):
        cfg = self.gpu_config()
        source = cfg.read_text(encoding="utf-8")
        for group in ("gpu", "gpu-sw"):
            selector = f'test-group = "{group}"'
            cfg.write_text(source.replace(selector, selector + '\nplatform = "cfg(windows)"'), encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, f"{group} must apply on every platform"):
                check_boundaries.check_nextest_gpu_coverage(self.root)


class NextestMemoryHeavyTests(unittest.TestCase):
    def setUp(self):
        self.data = check_boundaries.tomllib.loads(Path(".config/nextest.toml").read_text(encoding="utf-8"))
        self.overrides = self.data["profile"]["default"]["overrides"]
        self.rule = next(entry for entry in self.overrides if entry.get("test-group") == "memory-heavy")

    def test_stress_cases_match_rust_modules_and_exclude_light_tests(self):
        check_boundaries.check_nextest_memory_heavy(self.data)
        original = self.rule["filter"]
        for changed in (original.replace("budget_tests::", "renamed::"), original + " | binary_id(=nara_audio)"):
            self.rule["filter"] = changed
            with self.assertRaisesRegex(SystemExit, "memory-heavy"):
                check_boundaries.check_nextest_memory_heavy(self.data)

    def test_parallelism_cannot_drift(self):
        self.data["test-groups"]["memory-heavy"]["max-threads"] = 32
        with self.assertRaisesRegex(SystemExit, "max-threads"):
            check_boundaries.check_nextest_memory_heavy(self.data)

    def test_flat_and_directory_integration_targets(self):
        crates = Path("crates")
        for package, target, path in (
            ("nara_video", "playback", "tests/playback.rs"),
            ("nara_nav_bake", "integration", "tests/integration/main.rs"),
        ):
            targets = dict(check_boundaries.integration_targets(crates / package))
            self.assertEqual(targets[target], crates / package / path)
        self.assertIn("binary_id(=nara_video::playback) & test(=intra_checks_expanded_planes_even_when_chroma_is_shared)",
                      self.rule["filter"])

    def test_rejects_platform_restrictions(self):
        self.rule["platform"] = "cfg(windows)"
        with self.assertRaisesRegex(SystemExit, "platform"):
            check_boundaries.check_nextest_memory_heavy(self.data)

    def test_only_earlier_group_overrides_take_priority(self):
        competing = {"test-group": "gpu", "filter": "binary_id(=nara_video::playback)"}
        self.overrides.append(competing)
        self.overrides.insert(0, {"filter": "all()", "retries": 1})
        check_boundaries.check_nextest_memory_heavy(self.data)
        self.overrides.insert(0, competing)
        with self.assertRaisesRegex(SystemExit, "default.*preempt memory-heavy"):
            check_boundaries.check_nextest_memory_heavy(self.data)

    def test_gpu_conventions_cannot_preempt_memory_heavy(self):
        rule = {"test-group": "gpu", "filter": "binary_id(/_gpu$/)\n| test(/(^|::)gpu_native::/)"}
        profiles = {"child": {"overrides": [rule]}}
        for binary, case in (("demo::mesh_gpu", "large"), ("demo", "outer::gpu_native::large")):
            with self.subTest(binary=binary), self.assertRaisesRegex(SystemExit, "preempt memory-heavy"):
                check_boundaries.check_memory_group_priority(profiles, self.rule, {binary: {case}})

    def test_child_overrides_cannot_preempt_inherited_group(self):
        for profile, expression in (
            ("fast", "all()"),
            ("ci", "package(nara_geometry_gen)"),
            ("ci-sw-gpu", "(binary_id(=nara_audio) & test(/^dsp::/))"),
        ):
            with self.subTest(profile=profile):
                overrides = self.data["profile"][profile].setdefault("overrides", [])
                overrides.append({"test-group": "desktop", "filter": expression})
                with self.assertRaisesRegex(SystemExit, f"{profile}.*preempt memory-heavy"):
                    check_boundaries.check_nextest_memory_heavy(self.data)
                overrides.pop()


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

    def test_active_workspace_adr_requires_the_full_fret_pin(self):
        check_boundaries.check_fret_adr()
        with tempfile.TemporaryDirectory() as directory:
            adr = Path(directory) / "ADR-001.md"
            for revision in ("c97e9fdea88aa21dc079809726994ac1c667b88f", PIN[:10], PIN + "1"):
                adr.write_text(f"Active Fret revision `{revision}`.\n", encoding="utf-8")
                with self.subTest(revision=revision), self.assertRaisesRegex(SystemExit, PIN):
                    check_boundaries.check_fret_adr(adr)
            adr.write_text(f"Active Fret revision `{PIN}`.\n", encoding="utf-8")
            check_boundaries.check_fret_adr(adr)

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
            PINNED_SOURCE.replace("fret-ui", "other"),
            f"{GIT_SOURCE}?rev={PIN[:7]}#{PIN}",
            f"{GIT_SOURCE}?branch=main#{PIN}",
        ):
            with self.subTest(source=source):
                self.assert_rejects_source("Cargo.lock", source)


class SpriteDependencyTests(unittest.TestCase):
    def test_atlas_tools_are_excluded_from_shipping_and_playback(self):
        for name in ("tex-packer-core", "tex-packer-layout", "jagua-rs"):
            for bans in (check_boundaries.SHIPPING_BANS, check_boundaries.SHIPPING_ASSET_BANS,
                         check_boundaries.SPRITE_ANIM_BANS):
                self.assertRegex(name, bans)

    def test_playback_cannot_import_renderers(self):
        for name in ("wgpu", "winit", "nara_render_core", "nara_render_2d", "nara_render_3d", "image"):
            self.assertRegex(name, check_boundaries.SPRITE_ANIM_BANS)
        self.assertNotRegex("nara_scene", check_boundaries.SPRITE_ANIM_BANS)


class EditorDependencyTests(unittest.TestCase):
    def test_headless_layers_check_all_edges_and_feature_configurations(self):
        normal_deps = {"nara_animation", "nara_sprite_anim", "dopesheet", "nara_dev_protocol"}
        no_pm_deps = set(normal_deps)

        def graph(selector, package, *features, edges):
            self.assertEqual(selector, "-p")
            self.assertEqual(package, "nara_editor_core")
            self.assertIn("--all-features", features)
            self.assertIn("--target", features)
            self.assertIn("all", features)
            if edges == "no-proc-macro":
                return no_pm_deps | {package}
            self.assertEqual(edges, "normal,build,dev")
            return normal_deps | {package}

        with patch.object(check_boundaries, "packages", side_effect=graph):
            check_boundaries.check_headless_editor_boundaries()
            for forbidden in (
                "wgpu", "winit", "fret-base", "egui", "nara_editor_viewport_wgpu", "nara_project",
                "rapier2d", "rapier3d", "parry2d", "parry3d",
            ):
                with self.subTest(forbidden=forbidden):
                    normal_deps.add(forbidden)
                    try:
                        with self.assertRaisesRegex(SystemExit, f"nara_editor_core .* includes forbidden packages: {forbidden}"):
                            check_boundaries.check_headless_editor_boundaries()
                    finally:
                        normal_deps.remove(forbidden)
            no_pm_deps.add("syn")
            try:
                with self.assertRaisesRegex(SystemExit, r"nara_editor_core .* includes forbidden packages: syn"):
                    check_boundaries.check_headless_editor_boundaries()
            finally:
                no_pm_deps.remove("syn")

    def test_gpu_viewport_rejects_native_shell_and_ui_dependencies(self):
        graph = {"nara_editor_core", "nara_editor_gizmo", "wgpu"}
        for forbidden in ("nara_editor", "fret-wgpu", "winit", "dockspace"):
            with self.subTest(forbidden=forbidden), patch.object(check_boundaries, "packages", return_value=graph | {forbidden}):
                with self.assertRaisesRegex(SystemExit, f"nara_editor_viewport_wgpu .* includes forbidden packages: {forbidden}"):
                    check_boundaries.check_editor_viewport_wgpu_boundaries()

    def test_reference_game_lockfiles_reject_even_dev_only_editor_packages(self):
        load = check_boundaries.tomllib.load
        for path in check_boundaries.LOCKFILES[1:]:
            def load_with_editor(stream):
                lock = load(stream)
                if Path(stream.name) == Path(path):
                    lock["package"].append({"name": "nara_editor_core", "version": "0.1.0"})
                return lock

            with self.subTest(path=path), patch.object(check_boundaries.tomllib, "load", side_effect=load_with_editor):
                with self.assertRaisesRegex(SystemExit, rf"{re.escape(path)} resolves editor package nara_editor_core"):
                    check_boundaries.check_locked_versions()

    def test_schema_only_physics_crates_reject_both_dimensions_and_f64_solvers(self):
        def run_with(target_pkg, extra):
            def fake_packages(selector, package, *features, edges):
                deps = {package}
                if package == target_pkg and "--no-default-features" in features:
                    deps.add(extra)
                return deps

            with patch.object(check_boundaries, "packages", side_effect=fake_packages):
                check_boundaries.check_core_dependency_boundaries()

        for pkg, extras in (
            ("nara_physics2d", ("rapier2d", "rapier2d-f64", "parry2d", "rapier3d", "parry3d-f64", "baryx-2d", "baryx-3d", "spade", "baryx-ragdoll", "baryx-softbody", "afterpose-baryx")),
            ("nara_physics3d", ("rapier3d", "rapier3d-f64", "parry3d", "rapier2d", "parry2d-f64", "baryx-3d", "baryx-2d")),
        ):
            for forbidden in extras:
                with self.subTest(package=pkg, forbidden=forbidden):
                    with self.assertRaisesRegex(SystemExit, rf"{pkg} .* includes forbidden packages: {re.escape(forbidden)}"):
                        run_with(pkg, forbidden)

    def test_baryx_physics_backend_isolation_forbids_rapier_and_opposite_dimension(self):
        def run_with(target_pkg, extra):
            def fake_packages(selector, package, *features, edges):
                deps = {package, "baryx-2d" if package == "nara_physics2d" else "baryx-3d"}
                if "reelback" in features:
                    deps.update(("reelback-core", "reelback-baryx"))
                if package == target_pkg:
                    deps.add(extra)
                return deps

            with patch.object(check_boundaries, "packages", side_effect=fake_packages):
                check_boundaries.check_physics_backend_isolation()

        # Cross-dimensional `baryx-character` (with `--features 2d`) is allowed in 2D physics;
        # enabling its 3D feature pulls `baryx-3d`/`baryx-geom3d`, which `BARYX_3D` rejects.
        run_with("nara_physics2d", "baryx-character")
        run_with("nara_physics3d", "baryx-character")
        self.assertIsNone(re.match(rf"^(?:{check_boundaries.BARYX_3D})$", "baryx-character"))

        for pkg, extras in (
            ("nara_physics2d", ("rapier2d", "parry2d", "baryx-3d", "baryx-geom3d", "baryx-vehicle", "baryx-vhacd", "baryx-ragdoll", "baryx-softbody", "afterpose-baryx")),
            ("nara_physics3d", ("rapier3d", "parry3d", "baryx-2d", "baryx-geom2d")),
        ):
            for forbidden in extras:
                with self.subTest(package=pkg, baryx_forbidden=forbidden):
                    with self.assertRaisesRegex(SystemExit, rf"{pkg} .* includes forbidden packages: {re.escape(forbidden)}"):
                        run_with(pkg, forbidden)


class BoundaryCliTests(unittest.TestCase):
    def test_skip_webgpu_tests_preserves_every_other_boundary_call(self):
        with ExitStack() as stack:
            checks = {
                name: stack.enter_context(patch.object(check_boundaries, name))
                for name in vars(check_boundaries)
                if name.startswith("check_") and name != "check_webgpu_binding_budgets"
            }
            stack.enter_context(patch.object(check_boundaries, "resolved_features", return_value={}))
            packages = stack.enter_context(patch.object(
                check_boundaries, "packages", return_value={"nara_nav", "nara_world_3d"},
            ))
            run = stack.enter_context(patch.object(check_boundaries.subprocess, "run"))
            stack.enter_context(redirect_stdout(StringIO()))

            check_boundaries.main([])
            run.assert_called_once()
            command = run.call_args.args[0]
            self.assertEqual(command[:2], ["cargo", "test"])
            self.assertIn("webgpu_core_", command)
            self.assertIn("nara_render_2d", command)
            features = command[command.index("--features") + 1].split(",")
            self.assertIn("nara_render_2d/wgpu", features)
            self.assertIn("nara_render_2d/sprite-render", features)
            self.assertIn("nara_vfx_3d", command)
            self.assertIn("nara_post_process_3d", command)
            self.assertIn("nara_vfx_3d/wgpu", command[command.index("--features") + 1].split(","))
            checks["check_gameplay_boundaries"].assert_called_once_with()
            checks["check_workspace_dag_health"].assert_called_once_with()
            for gate in ("workspace_manifests", "frozen_sources", "core_isolation", "video_web_targets", "profiler_features"):
                checks[f"check_dw10_{gate}"].assert_called_once_with()
            for gate in ("shipping_graph", "shipping_licenses"):
                self.assertEqual(checks[f"check_dw10_{gate}"].call_count, 20)
            self.assertTrue(checks["check_locked_versions"].called)
            self.assertTrue(checks["check_fret_adr"].called)
            self.assertTrue(checks["check_rust_sources"].called)
            self.assertTrue(checks["check_shipping_profile_selection"].called)
            self.assertEqual(
                [call.args for call in checks["check_reference_game_profiles"].call_args_list],
                [("reference-game",), ("reference-game-3d",)],
            )
            selections = {
                (profile, tuple(target)): forbidden
                for (profile, forbidden, *target), _ in checks["check_shipping_profile_selection"].call_args_list
            }
            for profile in ("2d", "full-2d"):
                for target in ((), ("--target", "wasm32-unknown-unknown")):
                    for forbidden in check_boundaries.FLAT_PROFILE_BANS.split("|"):
                        self.assertRegex(forbidden, selections[profile, target])
            self.assertEqual(
                [call.args for call in checks["check_stock_wasm_shader_compilers"].call_args_list],
                [("full-2d",), ("full-3d",)],
            )
            mocks = [*checks.values(), packages]
            baseline = [list(mock.call_args_list) for mock in mocks]
            for mock in [*mocks, run]:
                mock.reset_mock()

            check_boundaries.main(["--skip-webgpu-tests"])
            run.assert_not_called()
            self.assertEqual([mock.call_args_list for mock in mocks], baseline)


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


class UiInspectAndCaptureBoundaryTests(unittest.TestCase):
    def test_ui_inspect_is_gpu_free_and_requires_fret_devtools_and_protocol(self):
        def fake_tree(command, text=True):
            if "nara_ui" in command:
                return "nara_ui v0.1.0\nfret-devtools v0.1.0\nnara_dev_protocol v0.1.0\n"
            return "nara_dev_capture v0.1.0\nnara_render_3d v0.1.0\n"

        with patch.object(check_boundaries.subprocess, "check_output", side_effect=fake_tree):
            check_boundaries.check_ui_inspect_and_capture_boundaries()

        for forbidden in ("wgpu", "winit", "fret-wgpu", "nara_render_host", "nara_dev_capture"):
            with self.subTest(forbidden=forbidden):
                with patch.object(
                    check_boundaries.subprocess,
                    "check_output",
                    return_value=f"nara_ui v0.1.0\nfret-devtools v0.1.0\nnara_dev_protocol v0.1.0\n{forbidden} v0.1.0\n",
                ):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_ui_inspect_and_capture_boundaries()

    def test_shipping_play_graph_rejects_ui_inspect_independently_of_debug_hud(self):
        with self.assertRaisesRegex(SystemExit, "nara_ui/ui-inspect"):
            check_boundaries.check_play_graph({"nara_ui": {"ui-inspect"}}, ("full-2d",), development=False)
        check_boundaries.check_play_graph(
            {
                "nara_ui": {"ui-inspect"},
                "nara_dev_protocol": set(),
                "nara_window": {"supervised-play"},
            },
            ("dev-agent",),
            development=True,
        )


class NetworkBoundaryTests(unittest.TestCase):
    targets = ((), ("--target", "wasm32-unknown-unknown"), ("--target", "all"))
    core = {"reelback", "reelback-core", "reelback-wire"}
    facade_features = {
        "net": {"rooms"},
        "net-rollback": {"rooms", "ecs", "rollback"},
        "headless,net": {"rooms"},
        "net-ecs": {"rooms", "ecs"},
        "headless,net-ecs": {"rooms", "ecs"},
        "headless,net,net-rollback": {"rooms", "ecs", "rollback"},
        "physics-2d,net": {"rooms", "physics-2d"},
        "physics-3d,net": {"rooms", "physics-3d"},
        "physics-2d,net-rollback": {"rooms", "ecs", "rollback", "physics-2d"},
        "physics-3d,net-rollback": {"rooms", "ecs", "rollback", "physics-3d"},
    }

    def graph(self, *args, edges):
        wasm = "wasm32-unknown-unknown" in args
        if args[1] == "nara_net_web":
            return self.core | {"nara_net", "nara_net_web"} | (
                {"reelback-webtransport-web", "web-sys"} if wasm else set())
        if args[1] == "nara":
            if any(f"full-{d},net-rollback" in args for d in ("2d", "3d")):
                return self.core | {"nara_net", "wgpu", "winit", "fret-base"} | ({"web-sys"} if wasm else set())
            if any(f"full-{d},net-browser" in args for d in ("2d", "3d")):
                return self.core | {"nara_net", "wgpu", "winit", "fret-base"} | (
                    {"nara_net_web", "reelback-webtransport-web", "web-sys"} if wasm else set())
            return {"nara"}
        if "--all-features" in args:
            return self.core | {"nara_net", "nara_physics2d", "nara_physics3d", "reelback-baryx",
                                "reelback-relay", "reelback-simnet", "reelback-trace"} | (
                set() if wasm else {"reelback-driver-tokio", "reelback-udp", "reelback-ws", "reelback-webtransport-native"})
        if "--features" not in args:
            return {"nara_net", "nara_reflect"}
        features = args[args.index("--features") + 1]
        dependencies = self.core | {"nara_net"}
        if features == "ws":
            return dependencies | (set() if wasm else {"reelback-ws", "reelback-driver-tokio", "tokio", "tokio-tungstenite", "rustls", "webpki-roots"})
        if features == "webtransport":
            return dependencies | (set() if wasm else {"reelback-webtransport-native", "reelback-driver-tokio", "tokio", "wtransport", "quinn"})
        if features != "rooms":
            dependencies.add("nara_ecs")
        if "rollback" in features:
            dependencies.update(("nara_app", "nara_input"))
        for dimension in ("2d", "3d"):
            if f"physics-{dimension}" in features:
                dependencies.add(f"nara_physics{dimension}")
        return dependencies

    def facade_graph(self, *args):
        if args[1] == "nara_net":
            return {"reelback-ws": {"webpki-roots"}}
        selection = args[args.index("--features") + 1]
        return dict.fromkeys(("nara", "nara_core", "nara_reflect", "nara_ecs", "nara_app",
                              "nara_input", "nara_physics2d", "nara_physics3d",
                              "reelback", "reelback-core", "reelback-wire"), set()) | {
            "nara_net": self.facade_features[selection].copy(),
        }

    def test_checks_every_network_feature_selection_and_target(self):
        with (patch.object(check_boundaries, "packages", side_effect=self.graph) as graph,
              patch.object(check_boundaries, "resolved_features", side_effect=self.facade_graph) as features):
            check_boundaries.check_network_boundaries()
        net_calls = {(call.args[2:], call.kwargs["edges"]) for call in graph.call_args_list
                     if call.args[1] == "nara_net"}
        expected = set()
        for target in self.targets:
            for selection in ((), ("--features", "rooms"), ("--features", "ecs"), ("--features", "rollback"),
                              ("--features", "rollback,physics-2d"), ("--features", "rollback,physics-3d")):
                options = ("--no-default-features", *selection, *target)
                expected.add((options, "normal,build,dev"))
                if not selection or "rooms" in selection:
                    expected.add((options, "normal,build"))
            expected.add((("--all-features", *target), "normal,build,dev"))
            if "all" not in target:
                expected.add((("--no-default-features", "--features", "ws", *target), "normal,build"))
                expected.add((("--no-default-features", "--features", "webtransport", *target), "normal,build"))
        self.assertEqual(net_calls, expected)
        features.assert_any_call("-p", "nara_net", "--no-default-features", "--features", "ws")
        self.assertEqual({call.args[4:] for call in features.call_args_list if call.args[1] == "nara"}, {
            (selection, *target) for selection in self.facade_features for target in self.targets
        })
        self.assertEqual({call.args[2:] for call in graph.call_args_list
                          if call.args[1] == "nara" and call.kwargs["edges"] == "normal,build"}, {
            (*flags, *target) for target in self.targets[:2] for flags in [(), *(
                ("--no-default-features", "--features", profile) for profile in (
                    "headless", "2d", "3d", "full-2d", "full-3d",
                    "full-2d,net-rollback", "full-3d,net-rollback",
                    "full-2d,net-browser", "full-3d,net-browser"))]
        } | {("--target", "all"), ("--no-default-features", "--features", "headless", "--target", "all")})

    def assert_mutation_rejected(self, options, name, *, remove=False):
        def mutated(*args, edges):
            graph = self.graph(*args, edges=edges)
            if args == options:
                return graph - {name} if remove else graph | {name}
            return graph

        problem = "missing required" if remove else "includes forbidden"
        with (self.subTest(options=options, name=name, remove=remove),
              patch.object(check_boundaries, "packages", mutated),
              patch.object(check_boundaries, "resolved_features", self.facade_graph),
              self.assertRaisesRegex(SystemExit, f"{problem} packages: {name}$")):
            check_boundaries.check_network_boundaries()

    def test_rejects_host_dependencies_from_every_network_configuration(self):
        with (patch.object(check_boundaries, "packages", side_effect=self.graph) as graph,
              patch.object(check_boundaries, "resolved_features", side_effect=self.facade_graph)):
            check_boundaries.check_network_boundaries()
        for call in graph.call_args_list:
            if call.args[1] != "nara_net" and "headless" not in call.args:
                continue
            for dependency in ("wgpu", "wgpu-core", "winit", "web-sys", "nara_window", "nara_render_core",
                               "nara_render_2d", "nara_render_3d", "nara_ui", "nara_audio", "fret", "fret-wgpu",
                               "nara_editor", "nara_editor_core", "dockspace", "dockspace-ui", "nara_net_web",
                               "reelback-webtransport-web"):
                self.assert_mutation_rejected(call.args, dependency)

    def test_network_transport_isolation_and_driver_presence(self):
        native = ("reelback-driver-tokio", "reelback-udp", "reelback-ws", "reelback-webtransport-native", "reelback-webrtc", "reelback-steam")
        for target in self.targets[:2]:
            all_features = ("-p", "nara_net", "--all-features", *target)
            for name in (*self.core, "reelback-baryx", "reelback-relay", "reelback-simnet", "reelback-trace"):
                self.assert_mutation_rejected(all_features, name, remove=True)
            if target:
                for name in (*native, "tokio", "wtransport", "quinn", "tokio-tungstenite"):
                    self.assert_mutation_rejected(all_features, name)
            else:
                for name in ("reelback-driver-tokio", "reelback-udp", "reelback-ws", "reelback-webtransport-native"):
                    self.assert_mutation_rejected(all_features, name, remove=True)
            for dimension in ("2d", "3d"):
                options = ("-p", "nara", "--no-default-features", "--features", f"full-{dimension},net-rollback", *target)
                for name in native if target else ("web-sys", "nara_net_web", "reelback-webtransport-web"):
                    self.assert_mutation_rejected(options, name)
                for name in (*self.core, "nara_net"):
                    self.assert_mutation_rejected(options, name, remove=True)
                browser_opts = ("-p", "nara", "--no-default-features", "--features", f"full-{dimension},net-browser", *target)
                if target:
                    for name in ("nara_net_web", "reelback-webtransport-web", "web-sys"):
                        self.assert_mutation_rejected(browser_opts, name, remove=True)
                    for name in (*native, "tokio"):
                        self.assert_mutation_rejected(browser_opts, name)
                else:
                    for name in ("nara_net_web", "reelback-webtransport-web", "web-sys", *native):
                        self.assert_mutation_rejected(browser_opts, name)
            for flags in ((), ("--features", "rooms")):
                options = ("-p", "nara_net", "--no-default-features", *flags, *target)
                for name in (*native, "tokio", "tokio-tungstenite", "wtransport", "quinn", "quinn-proto",
                             "quinn-udp", "tungstenite", "str0m"):
                    self.assert_mutation_rejected(options, name)

    def test_native_ws_requires_driver_roots_and_tls_packages(self):
        args = ("-p", "nara_net", "--no-default-features", "--features", "ws")
        for package in ("rustls", "webpki-roots"):
            self.assert_mutation_rejected(args, package, remove=True)
        with (patch.object(check_boundaries, "packages", side_effect=self.graph),
              patch.object(check_boundaries, "resolved_features", return_value={"reelback-ws": set()}),
              self.assertRaisesRegex(SystemExit, "reelback-ws/webpki-roots")):
            check_boundaries.check_network_boundaries()

    def test_facade_rejects_missing_or_excess_net_features_and_web_sys(self):
        for selection, problem in (
            ("net-ecs", ("ecs",)), ("physics-2d,net-rollback", ("physics-2d",)),
            ("physics-3d,net-rollback", ("physics-3d",)), ("physics-2d,net", ("rollback",)),
            *((feature, ("web-sys",)) for feature in self.facade_features),
        ):
            with self.subTest(selection=selection, problem=problem):
                def bad_wiring(*args):
                    graph = self.facade_graph(*args)
                    if selection in args:
                        if problem == ("web-sys",):
                            graph["web-sys"] = set()
                        else:
                            graph["nara_net"].symmetric_difference_update(problem)
                    return graph

                with (patch.object(check_boundaries, "packages", side_effect=self.graph),
                      patch.object(check_boundaries, "resolved_features", side_effect=bad_wiring)):
                    with self.assertRaisesRegex(SystemExit, problem[0]):
                        check_boundaries.check_network_boundaries()

    def test_network_remains_opt_in_for_all_stock_profiles(self):
        for target in self.targets:
            profiles = ("default", "headless") if "all" in target else ("default", "headless", "2d", "3d", "full-2d", "full-3d")
            for profile in profiles:
                flags = () if profile == "default" else ("--no-default-features", "--features", profile)
                for name in ("nara_net", "nara_net_web", "nara_spine2d", "spine2d", *self.core, "reelback-trace", "reelback-new-driver-2"):
                    self.assert_mutation_rejected(("-p", "nara", *flags, *target), name)

    def test_physics_backend_requires_only_the_selected_dimension_and_adapter(self):
        for dimension, other in (("2d", "3d"), ("3d", "2d")):
            for target in self.targets:
                for feature in ("baryx", "reelback"):
                    required = {f"baryx-{dimension}"}
                    banned = {f"baryx-{other}", f"nara_physics{other}", "nara_net"}
                    if feature == "baryx":
                        banned.update(("reelback", "reelback-baryx", "reelback-core", "reelback-new-2"))
                    else:
                        required.update(("reelback-baryx", "reelback-core"))
                    for name in required | banned:
                        def graph(selector, package, *args, edges):
                            self.assertEqual(edges, "normal,build")
                            result = {f"baryx-{package[-2:]}"}
                            if "reelback" in args:
                                result.update(("reelback-baryx", "reelback-core"))
                            if package == f"nara_physics{dimension}" and args == (
                                    "--no-default-features", "--features", feature, *target):
                                result.symmetric_difference_update({name})
                            return result

                        with (self.subTest(dimension=dimension, feature=feature, target=target, name=name),
                              patch.object(check_boundaries, "packages", graph),
                              self.assertRaisesRegex(SystemExit, f"packages: {name}$")):
                            check_boundaries.check_physics_backend_isolation()


class NetworkLockfileTests(unittest.TestCase):
    def test_missing_duplicate_version_and_source_mutations_per_identity(self):
        for path in check_boundaries.LOCKFILES:
            with Path(path).open("rb") as stream:
                entries = check_boundaries.tomllib.load(stream)["package"]
            names = set(check_boundaries.COMMON_PINS) | {"afterpose"}
            if path in ("Cargo.lock", "reference-game-3d/Cargo.lock"):
                names.add("afterpose-baozi")
            if path == "Cargo.lock":
                reelback_family = {e["name"] for e in entries if e["name"].startswith("reelback")}
                baryx_family = {e["name"] for e in entries if e["name"].startswith("baryx-")}
                self.assertEqual(reelback_family, set(check_boundaries.REELBACK_PACKAGES))
                self.assertEqual(baryx_family, set(check_boundaries.BARYX_PACKAGES))
                names.update(reelback_family | baryx_family | {"afterpose-baryx", "spine2d"})
            pinned = [e for e in entries if e["name"] in names]
            check_boundaries.check_registry_identities(path, pinned)
            for entry in pinned:
                name = entry["name"]
                rest = [e for e in pinned if e is not entry]
                local = {"name": name, "version": entry["version"]}
                for change in ([], [entry, entry], [entry, local], [local], [entry | {"version": "0.0.0"}],
                               [entry | {"source": "git+https://example.org/test"}],
                               [entry | {"source": "registry+https://example.org/index"}]):
                    with (self.subTest(path=path, name=name, change=change),
                          self.assertRaisesRegex(SystemExit, rf"{re.escape(path)} .*{name}")):
                        check_boundaries.check_registry_identities(path, rest + change)

    def test_reference_locks_allow_inactive_nara_net_and_optional_baryx_but_no_reelback(self):
        for path in check_boundaries.LOCKFILES[1:]:
            with Path(path).open("rb") as stream:
                entries = check_boundaries.tomllib.load(stream)["package"]
            check_boundaries.check_registry_identities(path, entries)
            for name, version in (("reelback", "0.2.0"), ("reelback-core", "0.2.0"), ("reelback-trace", "0.2.0"),
                                  ("reelback-future", "0.2.0"), ("spine2d", "0.6.0"), ("spine2d-wgpu", "0.6.0")):
                extra = {"name": name, "version": version, "source": check_boundaries.REGISTRY_SOURCE}
                with self.subTest(path=path, name=name), self.assertRaisesRegex(SystemExit, name):
                    check_boundaries.check_registry_identities(path, entries + [extra])
            for name, version in (("baryx-2d", "0.7.0"), ("afterpose-baryx", "0.6.0")):
                extra = {"name": name, "version": version, "source": check_boundaries.REGISTRY_SOURCE}
                check_boundaries.check_registry_identities(path, entries + [extra])
                with self.subTest(path=path, name=name), self.assertRaisesRegex(SystemExit, name):
                    check_boundaries.check_registry_identities(path, entries + [extra, extra])


class WorkspaceDagTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def crate(self, name, dependencies=""):
        directory = self.root / "crates" / name
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "1.0.0"\n{dependencies}\n', encoding="utf-8",
        )

    def test_nested_cli_member_has_one_inventory(self):
        self.crate("cli", '[dependencies]\nargs = "1"')
        (self.root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/cli"]\n[workspace.dependencies]\nargs = {path="crates/cli/capture_args"}', encoding="utf-8")
        member = self.root / "crates/cli/capture_args"
        (member / "src").mkdir(parents=True)
        (member / "Cargo.toml").write_text('[package]\nname = "args"', encoding="utf-8")
        (member / "src/lib.rs").write_text("#[test] fn contract() {}", encoding="utf-8")
        self.assertIn((member, "args", member / "src"), list(check_boundaries.workspace_members(self.root)))
        self.assertEqual(check_boundaries.check_workspace_dag_health(self.root), (1, 1))
        self.assertIn(("args", "contract"), [(binary, test) for binary, test, *_ in check_boundaries.workspace_test_cases(self.root)])

    def test_real_workspace(self):
        required, full = check_boundaries.check_workspace_dag_health(Path(__file__).resolve().parents[1])
        self.assertLessEqual(required, check_boundaries.MAX_REQUIRED_DEPTH)
        self.assertLessEqual(full, check_boundaries.MAX_FULL_DEPTH)
        self.assertGreaterEqual(full, required)

    def test_cycle_through_optional_and_target_build_dependencies(self):
        self.crate("a", '[dependencies]\nb = { version = "1", optional = true }')
        self.crate("b", '[target."cfg(windows)".build-dependencies]\nalias = { package = "a", version = "1" }')
        with self.assertRaisesRegex(SystemExit, "cycle: a -> b -> a"):
            check_boundaries.check_workspace_dag_health(self.root)

    def test_cycle_through_root_and_shot_manifests(self):
        self.crate("game", '[dependencies]\nnara_shot = { version = "1", optional = true }')
        (self.root / "Cargo.toml").write_text(
            '[package]\nname = "nara"\n[dependencies]\ngame = { version = "1", optional = true }', encoding="utf-8",
        )
        shot = self.root / "tools/nara_shot/Cargo.toml"
        shot.parent.mkdir(parents=True)
        shot.write_text('[package]\nname = "nara_shot"\n[dependencies]\nnara = "1"', encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "cycle: (?:game|nara|nara_shot) ->") as raised:
            check_boundaries.check_workspace_dag_health(self.root)
        for package in ("game", "nara", "nara_shot"):
            self.assertIn(package, str(raised.exception))

    def test_required_depth_counts_edges_and_excludes_optional_and_dev(self):
        max_req = check_boundaries.MAX_REQUIRED_DEPTH
        self.crate("p0", f'[dev-dependencies]\np{max_req + 1} = "1"')
        for i in range(1, max_req + 1):
            self.crate(f"p{i}", f'[dependencies]\np{i-1} = "1"')
        self.crate(f"p{max_req + 1}", f'[dependencies]\np{max_req} = {{ version = "1", optional = true }}')
        with patch("builtins.print"):
            self.assertEqual(check_boundaries.check_workspace_dag_health(self.root), (max_req, max_req + 1))
        self.crate(f"p{max_req + 1}", f'[build-dependencies]\np{max_req} = "1"')
        with self.assertRaisesRegex(
            SystemExit,
            rf"Required DAG depth {max_req + 1} exceeds {max_req}: p{max_req + 1} -> p{max_req} .* -> p0",
        ):
            check_boundaries.check_workspace_dag_health(self.root)

    def test_proc_macro_leaves_excluded_from_depth(self):
        self.crate("pm", "[lib]\nproc-macro = true")
        self.crate("base", '[dependencies]\npm = "1"')
        self.crate("top", '[dependencies]\nbase = "1"')
        self.assertEqual(check_boundaries.check_workspace_dag_health(self.root), (1, 1))

    def test_full_depth_enforced_above_limit(self):
        max_full = check_boundaries.MAX_FULL_DEPTH
        self.crate("f0")
        for i in range(1, max_full + 2):
            self.crate(f"f{i}", f'[dependencies]\nf{i-1} = {{ version = "1", optional = true }}')
        with self.assertRaisesRegex(
            SystemExit,
            rf"Full DAG depth {max_full + 1} exceeds {max_full}: f{max_full + 1} -> f{max_full} .* -> f0",
        ):
            check_boundaries.check_workspace_dag_health(self.root)

    def test_pure_data_rejects_renamed_inherited_optional_gpu(self):
        (self.root / "Cargo.toml").write_text(
            '[workspace.dependencies]\ngpu = { package = "wgpu", version = "30" }', encoding="utf-8",
        )
        self.crate("nara_asset", '[target."cfg(unix)".dependencies]\ngpu = { workspace = true, optional = true }')
        with self.assertRaisesRegex(SystemExit, "pure-data dependency: nara_asset -> wgpu"):
            check_boundaries.check_workspace_dag_health(self.root)

    def test_suffix_table_has_one_owner(self):
        canonical = self.root / "crates/nara_asset_core/src/classification.rs"
        canonical.parent.mkdir(parents=True)
        canonical.touch()
        check_boundaries.check_asset_classification(self.root)
        duplicate = self.root / "crates/nara_asset/src/classification.rs"
        duplicate.parent.mkdir(parents=True)
        duplicate.touch()
        with self.assertRaisesRegex(SystemExit, "nara_asset_core/src/classification.rs"):
            check_boundaries.check_asset_classification(self.root)

    def test_pure_data_rejects_required_host_and_editor(self):
        for dep in ("winit", "nara_render_host", *check_boundaries.EDITOR_CRATES):
            with self.subTest(dep=dep):
                self.crate("nara_project", f'[dependencies]\n{dep} = "1"')
                with self.assertRaisesRegex(SystemExit, f"nara_project -> {dep}"):
                    check_boundaries.check_workspace_dag_health(self.root)

    def test_dimension_edges_in_both_directions(self):
        for owner, dep in (
            ("nara_render_2d", "nara_render_3d"),
            ("nara_render_2d", "nara_post_process_3d"),
            ("nara_render_3d", "nara_render_2d"),
            ("nara_physics3d", "nara_physics2d"),
        ):
            with self.subTest(owner=owner):
                self.crate(owner, f'[dependencies]\n{dep} = {{ version = "1", optional = true }}')
                with self.assertRaisesRegex(SystemExit, f"cross-dimension dependency: {owner} -> {dep}"):
                    check_boundaries.check_workspace_dag_health(self.root)
                self.crate(owner)


class CoreDependencyTests(unittest.TestCase):
    nav_profiles = {
        ("nara_nav", "2d"): {"nara_nav": {"2d"}, "hodox-grid": set()},
        ("nara_nav", "3d"): {"nara_nav": {"3d"}},
        ("nara_nav_bake", "2d"): {"nara_nav": {"2d"}, "nara_nav_bake": {"2d"}, "spade": set(), "hodox-grid": set()},
        ("nara_nav_bake", "3d"): {"nara_nav": {"3d"}, "nara_nav_bake": {"3d"}, "rerecast": set()},
        ("nara_nav_bake", "physics-3d"): {
            "nara_nav": {"3d"}, "nara_nav_bake": {"3d", "physics-3d"},
            "rerecast": set(), "nara_physics3d": set(),
        },
    }

    nav_profiles = {
        key: graph | {name: graph["nara_nav"] for name in ("hodox", "hodox-cook")}
        for key, graph in nav_profiles.items()
    }

    def test_asset_authoring_is_native_and_optional(self):
        cases = [
            ("nara_asset", ("--all-features", "--target", "wasm32-unknown-unknown"), "nara_asset_authoring"),
            ("nara_asset_authoring", ("--no-default-features", "--features", "authoring", "--target", "all"), "image"),
            ("nara_asset_formats", ("--target", "all"), "block_compression"),
        ]
        for profile in check_boundaries.SHIPPING_PROFILES:
            options = ("--no-default-features", "--features", profile, "--target", "all")
            cases.append(("nara", options, "nara_asset_authoring"))
        for owner, options, forbidden in cases:
            def graph(*args, edges):
                return {owner, forbidden} if args == ("-p", owner, *options) else set()

            with self.subTest(owner=owner, options=options), patch.object(check_boundaries, "packages", side_effect=graph):
                with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {forbidden}"):
                    check_boundaries.check_core_dependency_boundaries()
        self.assertTrue(check_boundaries.SHIPPING_ASSET_BANS.match("nara_asset_authoring"))

    def test_data_only_graphs_reject_app(self):
        for owner in ("nara_reflect", "nara_asset", "nara_manifest", "nara_render_settings", "nara_dev_protocol"):
            def graph(*args, edges):
                if args == ("-p", owner, "--no-default-features", "--target", "all"):
                    return {owner, "nara_app"}
                return set()

            with self.subTest(owner=owner), patch.object(check_boundaries, "packages", side_effect=graph):
                with self.assertRaisesRegex(SystemExit, "includes forbidden packages: nara_app"):
                    check_boundaries.check_core_dependency_boundaries()

    def test_rejects_3d_render_extensions_from_2d_profiles(self):
        for profile in ("2d", "full-2d"):
            for package in ("nara_render_data_3d", "nara_post_process_3d", "nara_vfx_3d", "nara_gi_3d", "nara_sprite_3d"):
                with self.subTest(profile=profile, package=package):
                    def graph(*args, edges):
                        if args == ("-p", "nara", "--no-default-features", "--features", profile, "--target", "all"):
                            return {"nara", package}
                        return set()

                    with patch.object(check_boundaries, "packages", side_effect=graph):
                        with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {package}$"):
                            check_boundaries.check_core_dependency_boundaries()

    def test_vfx_runtime_checks_normal_and_build_edges_on_all_targets(self):
        runtime = {"nara_vfx_3d", "nara_app", "nara_render_data", "nara_render_data_3d", "nara_scene"}
        with patch.object(check_boundaries, "packages", return_value=runtime) as graph:
            check_boundaries.check_vfx_3d_runtime()
        graph.assert_called_once_with(
            "-p", "nara_vfx_3d", "--no-default-features", "--features", "runtime", "--target", "all",
            edges="normal,build",
        )
        for package in ("wgpu", "winit", "nara_render_3d", "nara_shader_build", "wesl"):
            with self.subTest(package=package), patch.object(
                check_boundaries, "packages", return_value=runtime | {package},
            ):
                with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {package}$"):
                    check_boundaries.check_vfx_3d_runtime()

    def test_renderer_graphs_reject_inverted_ui_and_dimension_edges(self):
        for owner, forbidden in (
            ("nara_render_shaders", "wgpu"),
            ("nara_render_shaders", "nara_render_frame"),
            ("nara_render_shaders", "nara_render_host"),
            ("nara_render_shaders", "nara_post_process"),
            ("nara_render_frame", "wgpu"),
            ("nara_render_frame", "nara_render_core"),
            ("nara_render_frame", "nara_render_host"),
            ("nara_render_frame", "nara_post_process"),
            ("nara_render_core", "winit"),
            ("nara_render_core", "nara_render_host"),
            ("nara_render_core", "nara_post_process"),
            ("nara_render_core", "nara_ui"),
            ("nara_render_core", "nara_render_2d"),
            ("nara_render_core", "nara_render_data_3d"),
            ("nara_render_host", "nara_post_process"),
            ("nara_render_host", "nara_ui"),
            ("nara_render_host", "nara_render_3d"),
            ("nara_render_host", "nara_world_3d"),
            ("nara_post_process", "winit"),
            ("nara_post_process", "nara_render_host"),
            ("nara_post_process", "nara_render_2d"),
            ("nara_post_process", "nara_render_3d"),
            ("nara_post_process", "nara_post_process_3d"),
            ("nara_post_process", "nara_gi_3d"),
            ("nara_post_process", "nara_vfx_3d"),
            ("nara_post_process", "nara_world_3d"),
            ("nara_post_process", "nara_ui"),
            ("nara_render_2d", "nara_render_host"),
            ("nara_render_2d", "nara_post_process"),
            ("nara_render_2d", "nara_ui"),
            ("nara_render_2d", "nara_post_process_3d"),
            ("nara_render_2d", "nara_render_3d"),
            ("nara_render_2d", "nara_render_data_3d"),
            ("nara_render_3d", "nara_render_host"),
            ("nara_render_3d", "nara_render_2d"),
            ("nara_render_3d", "nara_vfx_3d"),
            ("nara_vfx_3d", "nara_render_host"),
            ("nara_vfx_3d", "winit"),
            ("nara_world_3d", "nara_render_host"),
            ("nara_post_process_3d", "nara_render_host"),
            ("nara_post_process_3d", "nara_ui"),
            ("nara_post_process_3d", "nara_render_2d"),
            ("nara_ui", "nara_render_host"),
        ):
            with self.subTest(owner=owner, forbidden=forbidden):
                def graph(*args, edges):
                    self.assertEqual(edges, "normal,build")
                    if args == ("-p", owner, "--all-features", "--target", "all"):
                        return {owner, forbidden}
                    return set()

                with patch.object(check_boundaries, "packages", side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_renderer_boundaries()

        for forbidden in ("flate2", "crc32fast"):
            with self.subTest(owner="nara_render_core/runtime", forbidden=forbidden):
                def graph(*args, edges):
                    self.assertEqual(edges, "normal,build")
                    if args[0:2] == ("-p", "nara_render_core") and "--no-default-features" in args:
                        return {"nara_render_core", forbidden}
                    return set()

                with patch.object(check_boundaries, "packages", side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_renderer_boundaries()

    def test_render_core_rejects_direct_host_dependencies_and_cycles(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            core = root / "core"
            post = root / "post"
            core.mkdir()
            post.mkdir()
            manifest = core / "Cargo.toml"
            post_manifest = post / "Cargo.toml"
            post_manifest.write_text('[dependencies]\nnara_render_shaders = "0.1"\n', encoding="utf-8")
            for dep in (
                "winit", "js-sys", "wasm-bindgen", "flate2", "crc32fast",
                "bevy_platform", "nara_render_host", "nara_post_process",
            ):
                with self.subTest(dep=dep):
                    manifest.write_text(f'[dependencies]\n"{dep}" = "1"\n', encoding="utf-8")
                    with self.assertRaisesRegex(SystemExit, rf"forbidden host dependencies: {dep}$"):
                        check_boundaries.check_render_core_host_isolation(core, post)
            for forbidden_dev in ("nara_render_host", "nara_post_process"):
                with self.subTest(dev_dep=forbidden_dev):
                    manifest.write_text(f'[dev-dependencies]\n{forbidden_dev} = "0.1"\n', encoding="utf-8")
                    with self.assertRaisesRegex(
                        SystemExit, f"must not depend on {forbidden_dev} in dev-dependencies"
                    ):
                        check_boundaries.check_render_core_host_isolation(core, post)
            manifest.write_text("[dependencies]\n", encoding="utf-8")

            for forbidden in ("nara_render_host", "nara_post_process"):
                def graph(*args, edges, forbidden=forbidden):
                    self.assertEqual(edges, "normal,build,dev")
                    return {"nara_render_core", forbidden}

                with self.subTest(graph_forbidden=forbidden), patch.object(
                    check_boundaries, "packages", side_effect=graph
                ):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_render_core_host_isolation(core, post)

            post_manifest.write_text('[build-dependencies]\nnara_render_shaders = "0.1"\n', encoding="utf-8")
            with patch.object(check_boundaries, "packages", return_value={"nara_render_core"}):
                with self.assertRaisesRegex(
                    SystemExit, "must declare nara_render_shaders as a direct normal dependency"
                ):
                    check_boundaries.check_render_core_host_isolation(core, post)

    def test_headless_physics_profiles_require_their_simulation_packages(self):
        profiles = (
            (check_boundaries.check_headless_physics_2d, {"nara_physics2d"}),
            (check_boundaries.check_headless_3d_simulation,
             {"nara_physics3d", "nara_animation", "nara_world_3d"}),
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
            for forbidden in (
                "tempfile", "nara_dev_protocol", "nara_editor_core", "nara_manifest",
                "nara_bake_lighting", "nara_cook", "nara_project", "nara_cli", "nara_shot",
                "nara_nav_bake", "rerecast",
            ):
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
            *(("nara_reflect", package) for package in check_boundaries.ASSET_CRATES),
            *((package, host) for package in check_boundaries.ASSET_CRATES for host in ("wgpu", "winit")),
            *(("nara_asset_core", dep) for dep in ("lz4_flex", "ruzstd", "zstd", "ron", "image", "notify")),
            *(("nara_asset_npak", dep) for dep in ("image", "block_compression", "nara_asset_formats")),
            ("nara_scene", "nara_content"),
            ("nara_scene", "nara_save"),
            ("nara_physics", "rapier3d"),
            ("nara_physics", "wgpu"),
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

    def test_tooling_graphs_reject_gpu_window_and_other_dimension_dependencies(self):
        cases = (
            ("nara_manifest", ("--all-features", "--target", "all"), "normal,build",
             ("wgpu", "winit", "rapier2d", "rapier3d", "rerecast", "nara_audio")),
            ("nara_bake_lighting", ("--all-features", "--target", "all"), "normal,build", ("wgpu", "winit")),
            ("nara_nav_bake", ("--all-features", "--target", "all"), "normal,build", ("wgpu", "winit")),
            ("nara_cook", ("--all-features", "--target", "all"), "normal,build", ("wgpu", "winit")),
            ("nara_cook", ("--no-default-features", "--features", "2d", "--target", "all"), "normal,build",
             ("wgpu", "winit", "nara_physics3d", "rapier2d", "parry2d", "rapier3d", "parry3d", "rerecast",
              "nara_bake_lighting", "nara_pbr_shader", "nara_render_3d", "nara_render_data_3d", "nara_window", "nara_input")),
            ("nara_cook", ("--no-default-features", "--features", "2d", "--target", "all"), "normal,build,dev",
             ("rapier2d", "parry2d", "rapier3d", "parry3d")),
            ("nara_cook", ("--no-default-features", "--features", "3d", "--target", "all"), "normal,build",
             ("nara_render_2d", "nara_render_3d", "nara_window", "nara_input")),
        )
        for owner, options, target_edges, forbidden in cases:
            for dependency in forbidden:
                with self.subTest(owner=owner, options=options, edges=target_edges, dependency=dependency):
                    def graph(*args, edges):
                        self.assertIn(edges, ("normal,build", "normal,build,dev"))
                        allowed = {"nara_nav", "nara_nav_bake"}
                        if args[:2] == ("-p", "nara_cook"):
                            if "2d" in args:
                                allowed.update(("nara_physics2d", "nara_render_2d"))
                            if "3d" in args:
                                allowed.add("nara_physics3d")
                        if args == ("-p", owner, *options) and edges == target_edges:
                            return allowed | {dependency}
                        return allowed

                    with patch.object(check_boundaries, "packages", side_effect=graph), patch.object(
                        check_boundaries, "resolved_features", return_value={},
                    ):
                        with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {dependency}$"):
                            check_boundaries.check_tooling_boundaries()

    def test_cook_schema_2d_rejects_nara_render_data_3d(self):
        def allowed_packages(*args, edges):
            allowed = {"nara_nav", "nara_nav_bake"}
            if args[:2] == ("-p", "nara_cook"):
                if "2d" in args:
                    allowed.update(("nara_physics2d", "nara_render_2d"))
                if "3d" in args:
                    allowed.add("nara_physics3d")
            return allowed

        def features(*args):
            if "schema-2d" in args:
                return {"nara_cook": set(), "nara_render_data_3d": set()}
            return {"nara_cook": set(), "nara_render_data_3d": set()}

        with patch.object(check_boundaries, "packages", side_effect=allowed_packages), patch.object(
            check_boundaries, "resolved_features", side_effect=features,
        ):
            with self.assertRaisesRegex(SystemExit, r"includes forbidden packages: nara_render_data_3d$"):
                check_boundaries.check_tooling_boundaries()

    def test_render_data_3d_is_classified_as_3d_data_crate_and_flat_ban(self):
        self.assertIn("nara_render_data_3d", check_boundaries.DATA_CRATES)
        self.assertIn("nara_render_data_3d", check_boundaries.CRATES_3D)
        self.assertIn("nara_render_data_3d", check_boundaries.FLAT_PROFILE_BANS.split("|"))

    def test_ai_boundaries_cover_host_and_wasm(self):
        runtime = {"krisix", "krisix-spatial", "krisix-htn", "krisix-crowd"}
        profiles = {"default", *check_boundaries.SHIPPING_PROFILES}
        standalone = "runtime,cooked,spatial,htn,crowd"
        flat = "full-2d,ai-spatial,ai-htn,ai-crowd"
        spatial = "full-3d,ai-spatial,ai-htn,ai-crowd"
        flat_nav = "full-2d,ai-nav-2d"
        spatial_nav = "full-3d,ai-nav-3d"
        nav_required = {"nara_ai", "nara_nav", "hodox", "krisix-spatial"}
        seen = set()

        def graph(*args, edges):
            self.assertEqual(edges, "normal,build")
            wasm = "wasm32-unknown-unknown" in args
            profile = args[-1] if "--features" in args else "default"
            self.assertEqual(args[1], "nara_ai" if profile == standalone else "nara")
            self.assertEqual("--no-default-features" in args, profile != "default")
            seen.add((wasm, profile))
            if profile in profiles:
                result = set()
            elif profile in (flat_nav, spatial_nav):
                result = set(nav_required)
            else:
                result = runtime | {"nara_ai"}
            if (wasm, profile) == inject:
                result = (result | extra) - missing
            return result

        inject = None
        with patch.object(check_boundaries, "packages", side_effect=graph):
            check_boundaries.check_ai_boundaries()
            self.assertEqual(seen, {(w, p) for w in (True, False)
                                    for p in profiles | {standalone, flat, spatial, flat_nav, spatial_nav}})
            for inject in sorted(seen):
                _, profile = inject
                banned = {"krisix-cook"}
                if profile in profiles:
                    banned |= {"nara_ai", "krisix", "krisix-future"}
                elif profile == standalone:
                    banned |= {"wgpu", "winit", "nara_editor_core", "nara_asset_authoring", "nara_cook", "nara_nav"}
                elif profile in (flat, flat_nav):
                    banned |= {"nara_render_3d", "nara_physics3d", "nara_sprite_3d", "nara_gridmap_3d", "nara_gridmap_3d_bridge",
                               "nara_pbr_shader", "rerecast", "afterpose-baryx"}
                elif profile in (spatial, spatial_nav):
                    banned |= {"baryx-2d", "spade"}
                if profile in (flat, spatial, flat_nav, spatial_nav):
                    banned |= {"nara_asset_authoring", "zstd-sys" if inject[0] else "web-sys"}
                for name in banned:
                    extra, missing = {name}, set()
                    with self.subTest(case=inject, forbidden=name), self.assertRaisesRegex(SystemExit, name):
                        check_boundaries.check_ai_boundaries()
                if profile not in profiles:
                    req = nav_required if profile in (flat_nav, spatial_nav) else runtime
                    for name in req:
                        extra, missing = set(), {name}
                        with self.subTest(case=inject, required=name), self.assertRaisesRegex(SystemExit, name):
                            check_boundaries.check_ai_boundaries()
        for pattern in (check_boundaries.SHIPPING_BANS, check_boundaries.SHIPPING_ASSET_BANS):
            self.assertRegex("krisix-cook", pattern)

    def test_navigation_graphs_reject_unselected_dimension_and_baking_dependencies(self):
        for name in ("hodox-bake", "hodox-oracle", "rerecast", "spade"):
            self.assertRegex(name, check_boundaries.SHIPPING_BANS)
        three_d = ("nara_physics3d", "rapier3d", "parry3d", "rerecast")
        other_2d = ("nara_physics2d", "rapier2d", "parry2d", "spade")
        cases = (
            ("nara_nav", "2d", (*three_d, "nara_nav_bake", "hodox-bake", "hodox-oracle", "spade", "ron")),
            ("nara_nav", "3d", (*other_2d, "nara_nav_bake", "hodox-bake", "hodox-oracle", "rerecast", "ron")),
            ("nara_nav_bake", "2d", three_d),
            ("nara_nav_bake", "3d", (*other_2d, "nara_physics3d")),
            ("nara_nav_bake", "physics-3d", other_2d),
        )
        for package, feature, forbidden in cases:
            for dependency in forbidden:
                with self.subTest(package=package, feature=feature, dependency=dependency):
                    def graph(*args):
                        self.assertEqual(args[-2:], ("--target", "all"))
                        selected = (args[1], args[4])
                        packages = self.nav_profiles[selected]
                        return packages | {dependency: set()} if selected == (package, feature) else packages

                    with patch.object(check_boundaries, "packages", return_value={"nara_nav"}), \
                            patch.object(check_boundaries, "resolved_features", side_effect=graph):
                        with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {dependency}$"):
                            check_boundaries.check_navigation_boundaries()

    def test_grid_is_featureless_and_exclusive_to_2d(self):
        for profile, features in (("2d", None), ("2d", {"std"}), ("3d", set())):
            def graph(*args):
                selected = (args[1], args[4])
                packages = self.nav_profiles[selected].copy()
                if selected == ("nara_nav", profile):
                    if features is None:
                        packages.pop("hodox-grid")
                    else:
                        packages["hodox-grid"] = features
                return packages

            with self.subTest(profile=profile, features=features), \
                    patch.object(check_boundaries, "packages", return_value={"nara_nav"}), \
                    patch.object(check_boundaries, "resolved_features", side_effect=graph):
                with self.assertRaisesRegex(SystemExit, "hodox-grid"):
                    check_boundaries.check_navigation_boundaries()
        with self.assertRaisesRegex(SystemExit, "hodox-grid/std"):
            check_boundaries.check_play_graph({"hodox-grid": {"std"}}, ("--target", "wasm32-unknown-unknown"))

    def test_navigation_does_not_activate_the_opposite_runtime_feature(self):
        for dependency in ("nara_nav", "hodox", "hodox-cook"):
            for package, feature in self.nav_profiles:
                with self.subTest(package=package, feature=feature, dependency=dependency):
                    def graph(*args):
                        selected = (args[1], args[4])
                        packages = self.nav_profiles[selected]
                        if selected == (package, feature):
                            return packages | {dependency: {"2d", "3d"}}
                        return packages

                    with patch.object(check_boundaries, "packages", return_value={"nara_nav"}), \
                            patch.object(check_boundaries, "resolved_features", side_effect=graph):
                        with self.assertRaisesRegex(SystemExit, rf"{package} {feature} resolves {dependency} features"):
                            check_boundaries.check_navigation_boundaries()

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


class GridShippingTests(unittest.TestCase):
    def test_grid_presence_and_features_are_dimension_specific(self):
        for target in ((), ("--target", "wasm32-unknown-unknown")):
            for options, required in (
                (("--features", "full-2d"), True),
                (("--features", "nav-2d"), True),
                (("--features", "2d"), False),
                (("--features", "3d"), False),
                (("--features", "full-3d"), False),
                (("--manifest-path", "reference-game-3d/Cargo.toml", "--features", "desktop"), False),
            ):
                with self.subTest(target=target, options=options):
                    valid = {"hodox-grid": set()} if required else {}
                    check_boundaries.check_play_graph(valid, (*options, *target))
                    invalid = {} if required else {"hodox-grid": set()}
                    for graph in (invalid, {"hodox-grid": {"std"}}, {"hodox-grid": {"other"}}):
                        with self.assertRaisesRegex(SystemExit, "hodox-grid"):
                            check_boundaries.check_play_graph(graph, (*options, *target))
            ref_2d = ("--manifest-path", "reference-game/Cargo.toml", "--features", "desktop", *target)
            check_boundaries.check_play_graph({}, ref_2d)
            check_boundaries.check_play_graph({"hodox-grid": set()}, ref_2d)
            with self.assertRaisesRegex(SystemExit, "hodox-grid"):
                check_boundaries.check_play_graph({"hodox-grid": {"std"}}, ref_2d)

    def test_gate_b_and_both_tilemap_soak_configurations_run_in_ci(self):
        workflow = " ".join(Path(".github/workflows/ci.yml").read_text().split())
        self.assertRegex(workflow, r"cargo nextest run --locked -p nara --test hodox_gate_b .*?--features [^ ]+ --no-tests fail")
        self.assertRegex(workflow, r"--features (?![^ ]*nav-2d)[^ ]+ --test perf_soak -- --test-threads=1")
        self.assertRegex(workflow, r"--features [^ ]*nav-2d[^ ]* --test perf_soak -- render_2d::tilemap_edit_sync --exact")


class ShippingProfileSelectionTests(unittest.TestCase):
    graph = {"nara": set(), "nara_asset": {"cooked"}, "nara_scene": {"runtime"}}

    def test_compares_default_and_explicit_packages_and_features_on_host_and_wasm(self):
        for profile in check_boundaries.SHIPPING_PROFILES:
            graph = self.graph
            if profile == "full-2d":
                graph = graph | {"hodox-grid": set()}
            if profile in ("3d", "full-3d"):
                graph = graph | {"nara_vfx_3d": {"runtime", "wgpu"}}
            for target in ((), ("--target", "wasm32-unknown-unknown")):
                with self.subTest(profile=profile, target=target), patch.object(
                    check_boundaries, "resolved_features", return_value=graph,
                ) as resolve:
                    check_boundaries.check_shipping_profile_selection(
                        profile, check_boundaries.SHIPPING_ASSET_BANS, *target,
                    )
                    options = (*target, "--no-default-features", "--features", profile)
                    self.assertEqual(resolve.call_count, 2)
                    resolve.assert_any_call(*options)
                    resolve.assert_any_call("-p", "nara", *options)

    def test_3d_profiles_require_the_vfx_renderer(self):
        for profile in ("3d", "full-3d"):
            with self.subTest(profile=profile), patch.object(
                check_boundaries, "resolved_features", return_value=self.graph | {"nara_vfx_3d": {"runtime"}},
            ):
                with self.assertRaisesRegex(SystemExit, "must include 3D VFX simulation and rendering"):
                    check_boundaries.check_shipping_profile_selection(profile, check_boundaries.SHIPPING_BANS)

    def test_shipping_desktop_rejects_the_debug_graph(self):
        for feature in ("debug-draw", "gpu-timestamps"):
            with self.subTest(feature=feature), patch.object(
                check_boundaries, "resolved_features", return_value=self.graph | {"nara_render_core": {feature}},
            ):
                with self.assertRaisesRegex(SystemExit, f"Unexpected debug features.*{feature}"):
                    check_boundaries.check_play_features("--features", "desktop")

    def test_rejects_package_and_feature_differences_even_without_a_banned_dependency(self):
        base = self.graph | {"hodox-grid": set()}
        extra = base | {"nara_input": set()}
        for default, explicit, name in (
            (extra, base, "nara_input is present only with default selection"),
            (base, extra, "nara_input is present only with -p nara"),
            (base | {"nara_asset": {"runtime"}}, base, "nara_asset features"),
            (base | {"nara_scene": {"cooked"}}, base, "nara_scene features"),
        ):
            with self.subTest(name=name), patch.object(
                check_boundaries, "resolved_features", side_effect=[default, explicit],
            ):
                with self.assertRaisesRegex(SystemExit, name):
                    check_boundaries.check_shipping_profile_selection("full-2d", check_boundaries.SHIPPING_BANS)

    def test_dev_session_packages_are_rejected_on_native_and_wasm(self):
        for package in check_boundaries.DEV_SESSION_PACKAGES:
            for profile in check_boundaries.SHIPPING_PROFILES:
                for target in ((), ("--target", "wasm32-unknown-unknown")):
                    with self.subTest(package=package, profile=profile, target=target), patch.object(
                        check_boundaries, "resolved_features", return_value=self.graph | {package: set()},
                    ):
                        with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {package}$"):
                            check_boundaries.check_shipping_profile_selection(profile, check_boundaries.SHIPPING_BANS, *target)

    def test_rejects_leaks_even_if_both_selections_agree(self):
        for package in ("nara_cli", "nara_project", *check_boundaries.EDITOR_CRATES, "image", "ron", "fret-compiler", "fret-syntax"):
            with self.subTest(package=package), patch.object(
                check_boundaries, "resolved_features", return_value=self.graph | {package: set()},
            ):
                with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {package}$"):
                    check_boundaries.check_shipping_profile_selection("full-2d", check_boundaries.SHIPPING_ASSET_BANS)
        for package, feature in (("nara_asset", "authoring"), ("nara_scene", "cook")):
            with self.subTest(package=package, feature=feature), patch.object(
                check_boundaries, "resolved_features", return_value=self.graph | {package: {feature}},
            ):
                with self.assertRaisesRegex(SystemExit, f"Unexpected authoring features.*{package}/{feature}"):
                    check_boundaries.check_shipping_profile_selection("full-2d", check_boundaries.SHIPPING_BANS)

    def test_png_is_allowed_only_for_fret_bitmap_font_rasterization(self):
        graph = self.graph | {"hodox-grid": set(), "png": set(), "fret-render": {"raster-png"}}
        with patch.object(check_boundaries, "resolved_features", return_value=graph), patch.object(
            check_boundaries, "packages", return_value={"png", "fret-render"},
        ) as dependents:
            check_boundaries.check_shipping_profile_selection("full-2d", check_boundaries.SHIPPING_ASSET_BANS)
            dependents.return_value.add("nara_asset")
            with self.assertRaisesRegex(SystemExit, "includes forbidden packages: png$"):
                check_boundaries.check_shipping_profile_selection("full-2d", check_boundaries.SHIPPING_ASSET_BANS)


class AssetWatchTests(unittest.TestCase):
    def test_standalone_watch_uses_only_image_import_and_notifications(self):
        graph = {
            "nara_asset_authoring": {"hot-reload", "image-import", "runtime"},
            "nara_asset_formats": {"image-import", "runtime"},
            "image": set(),
            "notify": set(),
        }
        with patch.object(check_boundaries, "resolved_features", return_value=graph) as resolve:
            check_boundaries.check_asset_watch_boundaries()
        self.assertEqual(
            resolve.call_args_list,
            [
                call("-p", "nara_asset", "--no-default-features", "--features", "hot-reload", edges="normal"),
                call("-p", "nara", "--no-default-features", "--features", "asset-watch", edges="normal"),
            ],
        )

    def test_either_watcher_selection_rejects_project_authoring(self):
        baseline = {"image": set(), "notify": set()}
        for package in ("nara_asset", "nara"):
            for owner, features, reason in (
                ("ron", set(), r"forbidden packages: ron"),
                ("nara_asset_formats", {"authoring"}, r"project authoring in nara_asset_formats"),
                ("nara_asset_authoring", {"authoring"}, r"project authoring in nara_asset_authoring"),
            ):
                def graph(*args, edges):
                    return baseline | ({owner: features} if args[1] == package else {})

                with self.subTest(package=package, owner=owner), patch.object(
                    check_boundaries, "resolved_features", side_effect=graph,
                ):
                    with self.assertRaisesRegex(SystemExit, reason):
                        check_boundaries.check_asset_watch_boundaries()


class ShippingFretTests(unittest.TestCase):
    packages = {f"fret-{name}" for name in ("base", "core", "data", "render", "wgpu")}

    def test_default_reference_game_graph_excludes_play_and_cook(self):
        for game in ("reference-game", "reference-game-3d"):
            package = f"nara-{game}"
            for graph, reason in (
                ({package: {"default", "editor-play"}}, "editor-play"),
                ({package: {"default"}, "nara_cook": set()}, "nara_cook"),
                ({package: {"default"}, "nara_window": {"supervised-play"}}, "supervised-play"),
            ):
                with self.subTest(game=game, reason=reason), patch.object(
                    check_boundaries, "resolved_features", return_value=graph,
                ) as resolve:
                    with self.assertRaisesRegex(SystemExit, reason):
                        check_boundaries.check_reference_game_defaults(game)
                    resolve.assert_called_once_with("--manifest-path", f"{game}/Cargo.toml")

    def test_default_reference_games_exclude_asset_authoring_on_host_and_wasm(self):
        for game in ("reference-game", "reference-game-3d"):
            for target in ((), ("--target", "wasm32-unknown-unknown")):
                graph = {f"nara-{game}": {"default"}, "nara_asset_authoring": set()}
                with self.subTest(game=game, target=target), patch.object(
                    check_boundaries, "resolved_features", return_value=graph,
                ) as resolve:
                    with self.assertRaisesRegex(SystemExit, r"forbidden packages: nara_asset_authoring$"):
                        check_boundaries.check_reference_game_defaults(game, *target)
                    resolve.assert_called_once_with("--manifest-path", f"{game}/Cargo.toml", *target)

    def test_stock_games_reject_ai_and_network_in_each_shipping_graph(self):
        for game in ("reference-game", "reference-game-3d"):
            for feature in ("default", "desktop", "web"):
                for name in ("nara_ai", "krisix", "krisix-spatial", "nara_net", "reelback", "reelback-core", "reelback-trace"):
                    def graph(*args, edges):
                        return self.packages | ({name} if feature in args else set())

                    default = {name: set()} if feature == "default" else {}
                    with self.subTest(game=game, feature=feature, name=name), patch.object(
                        check_boundaries, "packages", side_effect=graph,
                    ), patch.object(check_boundaries, "resolved_features", return_value=default):
                        with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {name}$"):
                            check_boundaries.check_reference_game_profiles(game)

    def test_reference_games_accept_a_compiler_free_ui(self):
        for game in ("reference-game", "reference-game-3d"):
            with self.subTest(game=game), patch.object(check_boundaries, "packages", return_value=self.packages):
                check_boundaries.check_game_ui(
                    f"nara-{game}", "--manifest-path", f"{game}/Cargo.toml", "--features", "desktop",
                )

    def test_reference_games_reject_dependencies_selected_only_by_wasm_web(self):
        for game in ("reference-game", "reference-game-3d"):
            for forbidden in ("nara_nav_bake", "rerecast"):
                web = (
                    "-p", f"nara-{game}", "--manifest-path", f"{game}/Cargo.toml",
                    "--no-default-features", "--features", "web", "--target", "wasm32-unknown-unknown",
                )

                def graph(*args, edges):
                    return self.packages | {forbidden} if args == web else self.packages

                with self.subTest(game=game, forbidden=forbidden), patch.object(
                    check_boundaries, "packages", side_effect=graph,
                ), patch.object(check_boundaries, "resolved_features", return_value={}):
                    with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_reference_game_profiles(game)

    def test_reference_games_reject_source_packages_on_host_and_wasm(self):
        for game in ("reference-game", "reference-game-3d"):
            for target in ((), ("--target", "wasm32-unknown-unknown")):
                for package in ("fret-compiler", "fret-syntax"):
                    with self.subTest(game=game, target=target, package=package), patch.object(
                        check_boundaries, "packages", return_value=self.packages | {package},
                    ):
                        with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {package}$"):
                            check_boundaries.check_game_ui(
                                f"nara-{game}", "--manifest-path", f"{game}/Cargo.toml", "--features", "desktop", *target,
                            )


class ToolTargetTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.qualify = self.root / "tools/webgpu_e2e/qualify.py"
        self.qualify.parent.mkdir(parents=True)
        self.qualify.write_text('run([*CARGO, "build", "-p", "nara_cli", "--bin", "nara"], REPO, env)\n',
                                encoding="utf-8")
        self.doc = self.root / "README.md"
        self.doc.write_text(
            "cargo install --locked --path crates/nara_cli --bin nara\n"
            "Build with `cargo build --locked -p nara_shot --bin nara-shot`.\n"
            "cargo run --locked -p nara_cook --example cook_pbr_fixture -- -p game-argument\n",
            encoding="utf-8",
        )
        self.metadata = {"packages": [
            {"name": name, "dependencies": [], "manifest_path": str(self.root / path / "Cargo.toml"),
             "targets": [{"name": target, "kind": [kind]}]}
            for name, path, target, kind in (
                ("nara", ".", "nara", "lib"),
                ("nara_cli", "crates/nara_cli", "nara", "bin"),
                ("nara_shot", "tools/nara_shot", "nara-shot", "bin"),
                ("nara_cook", "crates/nara_cook", "cook_pbr_fixture", "example"),
                ("nara_project", "crates/nara_project", "nara_project", "lib"),
            )
        ]}

    def test_workspace_rejects_legacy_feature_declaration(self):
        manifest = check_boundaries.tomllib.loads('[features]\nlegacy-camera = []\n')
        self.metadata["packages"][0].update(manifest)
        with self.assertRaisesRegex(SystemExit, "nara declares retired feature legacy-camera"):
            self.check()

    def check(self, game_dependency=None):
        def workspace_metadata(command, *, cwd, encoding):
            if cwd == self.root:
                return json.dumps(self.metadata)
            dependencies = [game_dependency] if game_dependency and cwd.name == "reference-game" else []
            return json.dumps({"packages": [{"name": f"nara-{cwd.name}", "dependencies": dependencies}]})

        with patch.object(check_boundaries, "TOOL_COMMAND_DOCS", ("README.md",)), patch.object(
            check_boundaries.subprocess, "check_output", side_effect=workspace_metadata,
        ) as metadata:
            check_boundaries.check_workspace_manifests(self.root)
        self.assertEqual(metadata.call_args_list, [
            call(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                 cwd=self.root / workspace, encoding="utf-8")
            for workspace in (".", "reference-game", "reference-game-3d")
        ])

    def test_rejects_direct_ecs_dependency_in_reference_game(self):
        with self.assertRaisesRegex(SystemExit, "nara-reference-game has a direct normal dependency on bevy_ecs"):
            self.check({"name": "bevy_ecs", "kind": None})

    def test_accepts_the_resolved_binary_and_example_owners(self):
        self.check()

    def test_rejects_direct_ecs_dependencies_even_when_renamed_or_target_specific(self):
        for name in ("bevy_ecs", "bevy_ecs_macro_logic"):
            for kind in (None, "dev", "build"):
                with self.subTest(name=name, kind=kind):
                    self.metadata["packages"][0]["dependencies"] = [
                        {"name": name, "rename": "ecs", "kind": kind, "target": "cfg(unix)"}
                    ]
                    with self.assertRaisesRegex(SystemExit, f"nara has a direct .* dependency on {name}"):
                        self.check()

    def test_accepts_ecs_owners_and_facade_clients(self):
        check_boundaries.check_ecs_dependencies([
            {"name": name, "dependencies": [{"name": "bevy_ecs"}, {"name": "bevy_ecs_macro_logic"}]}
            for name in ("nara_ecs", "nara_ecs_derive", "nara_app")
        ])
        self.metadata["packages"][0]["dependencies"] = [{"name": "nara_ecs"}]
        self.check()

    def test_rejects_a_stale_qualifier_package(self):
        self.qualify.write_text(self.qualify.read_text(encoding="utf-8").replace("nara_cli", "nara_project"),
                                encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, r"qualify.py:1 references unknown bin target nara in nara_project"):
            self.check()

    def test_allows_standalone_fixture_builds_outside_repo(self):
        self.qualify.write_text(
            'run([*CARGO, "build", "--bin", "dw5_host"], project, env)\n'
            'run([*CARGO, "build", "-p", "nara_cli", "--bin", "nara"], REPO, env)\n',
            encoding="utf-8",
        )
        self.check()

    def test_rejects_stale_documented_tool_targets(self):
        for command, diagnostic in (
            ("cargo install --locked --path crates/nara_project --bin nara", "unknown bin target nara in nara_project"),
            ("cargo build --locked --features tool-shot --bin nara-shot", "unknown bin target nara-shot in nara"),
            ("cargo run --locked -p nara_project --example cook_pbr_fixture", "unknown example target cook_pbr_fixture in nara_project"),
            ("cargo run --locked -p nara_project -- cook", "nara_project, which has no binary target"),
            ("cargo run --locked -p nara_cli -- cook", "must select the nara_cli binary with --bin"),
        ):
            with self.subTest(command=command):
                self.doc.write_text(f"Use `{command}`.\n", encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, f"README.md:1.*{diagnostic}"):
                    self.check()


class GraphBoundaryTests(unittest.TestCase):
    def test_shipping_features_and_compilers(self):
        for name in ("ron", "nara_shader_build", "wesl", "nara_shader_graph", "nara_vfx_graph",
                     "graph-compiler", "fret-graph", "jellyflow", "jellyflow-layout"):
            with self.subTest(name=name), self.assertRaises(SystemExit):
                check_boundaries.check_graph_edges({name: set()}, "shipping")
        with self.assertRaises(SystemExit):
            check_boundaries.check_graph_edges({"nara": {"graph-authoring"}}, "shipping")
        for feature in check_boundaries.GRAPH_FEATURES:
            with self.subTest(feature=feature), self.assertRaises(SystemExit):
                check_boundaries.check_graph_edges({"nara_pbr_shader": {feature}}, "shipping")

    def test_cook_dimensions_and_matrix(self):
        enabled = {"nara_pbr_shader": {"graph-authoring"}}
        for dim, graph in (("2d", enabled), ("3d", {}), ("3d", {**enabled, "wgpu": set()}),
                           ("2d", {"nara_gi_3d": set()}), ("2d", {"nara_cook": {"graph-authoring"}})):
            with self.subTest(dim=dim, graph=graph), self.assertRaises(SystemExit):
                check_boundaries.check_graph_edges(graph, dim, dim)
        with patch.object(check_boundaries, "resolved_features", side_effect=lambda *a, edges:
                          enabled if "nara_cook" in a and "3d" in a else {}) as tree:
            check_boundaries.check_graph_authoring_boundaries(Path(__file__).resolve().parents[1])
            self.assertEqual(tree.call_count, 22)
            self.assertTrue(all(call.kwargs["edges"] == "normal" for call in tree.call_args_list))

    def test_module_guard_and_exact_pin(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "crates/nara_pbr_shader/src/lib.rs"
            source.parent.mkdir(parents=True)
            source.write_text('// #[cfg(feature = "graph-authoring")]\npub mod shader_graph;')
            for version, error in (("30.0.2", "wgpu"), ("=30.0.2", "shader_graph")):
                (root / "Cargo.toml").write_text(f'[workspace.dependencies]\nwgpu = "{version}"')
                with self.assertRaisesRegex(SystemExit, error):
                    check_boundaries.check_graph_authoring_boundaries(root)


class SourceSizeTests(unittest.TestCase):
    def test_enforces_root_src_limit_and_warns_above_crate_target(self):
        with tempfile.TemporaryDirectory() as directory, patch("builtins.print") as log:
            root = Path(directory)
            root_src = root / "src/lib.rs"
            root_src.parent.mkdir(parents=True)
            root_src.write_text("// facade\n" * 1_500, encoding="utf-8")
            for name, lines in (
                ("nara_project", 16_000),
                ("nara_render_data", 29_000),
                ("nara_render_2d", 46_000),
                ("nara_render_3d", 52_000),
            ):
                pkg = root / f"crates/{name}"
                src = pkg / "src/lib.rs"
                src.parent.mkdir(parents=True)
                (pkg / "Cargo.toml").touch()
                (pkg / "tests").mkdir()
                src.write_text("// code\n" * lines, encoding="utf-8")
            check_boundaries.check_source_size(root)
            printed = "\n".join(str(call.args[0]) for call in log.call_args_list if call.args)
            self.assertIn("root src: 1,500 Rust lines", printed)
            self.assertIn("Warning: crates/nara_render_2d/src has 46,000 estimated production Rust lines", printed)
            self.assertNotIn("Warning: crates/nara_render_3d/src", printed)
            (root / "crates/nara_render_3d/src/lib.rs").write_text("// code\n" * 60_500, encoding="utf-8")
            log.reset_mock()
            check_boundaries.check_source_size(root)
            printed = "\n".join(str(call.args[0]) for call in log.call_args_list if call.args)
            self.assertIn("Warning: crates/nara_render_3d/src has 60,500 estimated production Rust lines", printed)
            root_src.write_text("// facade\n" * 1_501, encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, r"root src has 1,501 Rust lines, above the 1,500-line limit"):
                check_boundaries.check_source_size(root)


class ProfileFeatureTests(unittest.TestCase):
    def test_root_smoke_and_narrow_ci_targets(self):
        manifest = check_boundaries.tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
        gates = {target["name"]: set(target["required-features"]) for target in manifest["test"]}

        def enabled(*features):
            pending = list(features)
            active = set()
            while pending:
                feature = pending.pop()
                if feature not in active:
                    active.add(feature)
                    pending.extend(manifest["features"].get(feature, ()))
            return {name for name, required in gates.items() if required <= active}

        for path in Path("tests").glob("*.rs"):
            self.assertIn(path.stem, gates)
        self.assertEqual(enabled("default"), set())
        for target, required in {
            "ai_root_observe": {"ai", "dev-agent"},
            "dw9_cross_track": {"dw9-cross-track", "runtime-core"},
            "dw10_cross_track": {"platform-mock", "runtime-core"},
            "gallery_first_game_capture": {"full-2d"},
            "net": {"net"},
            "partition_ledger_save": {"scene-cooked", "save"},
            "runtime_profiles": {"runtime-profile"},
        }.items():
            with self.subTest(target=target):
                self.assertEqual(gates[target], required)
                self.assertIn(target, enabled(*required))
                for omitted in required:
                    self.assertNotIn(target, enabled(*(required - {omitted})))
        for profile in ("headless", "2d", "3d", "full-2d", "full-3d"):
            self.assertIn("runtime_profiles", enabled(profile))
        self.assertNotIn("runtime_profiles", enabled("runtime-core"))
        self.assertNotIn("gallery_first_game_capture", enabled("2d"))
        self.assertNotIn("dw10_cross_track", enabled("runtime-window", "video-render"))
        self.assertIn("ai_root_observe", enabled("full-2d", "ai", "dev-agent"))
        self.assertIn("net", enabled("net-udp"))
        self.assertIn("partition_ledger_save", enabled("full-3d"))
        self.assertIn("dw9_cross_track", enabled("net-rollback", "audio", "scene-cooked"))
        self.assertIn("dw9_cross_track", enabled("presentation-ui", "ui-source", "dev-agent"))
        self.assertIn("dw9_cross_track", enabled("runtime-ui", "narrative", "content"))
        self.assertIn("dw10_cross_track", enabled("headless", "platform-mock"))
        self.assertIn("dw10_cross_track", enabled("video-render", "platform-mock"))

    def test_core_ci_covers_dw10_codec_and_world_ui(self):
        lines = Path(".github/workflows/ci.yml").read_text(encoding="utf-8").splitlines()
        workflow = "\n".join(line for line in lines if not line.lstrip().startswith("#"))
        steps = [" ".join(step.split()) for step in workflow.split("\n      - name: ")]
        core, = [step for step in steps if "cargo nextest run --locked --workspace " in step]
        self.assertIn("matrix.suite == 'core'", core)
        features = {flag for group in re.findall(r"--features (\S+)", core) for flag in group.split(",")}
        self.assertTrue({"nara/platform-mock", "nara_video/reference-codec"} <= features)
        self.assertIn("--tests", core)
        self.assertNotRegex(core, r"--exclude (?:nara|nara_video)\b")
        for profile, required in (("ci", "headless"), ("ci-sw-gpu", "video-render")):
            prefix = f"cargo nextest run --locked --profile {profile} -p nara --test dw10_cross_track "
            command, = [line.strip() for line in workflow.splitlines() if line.strip().startswith(prefix)]
            flags = command.split("--features ", 1)[1].split()[0].split(",")
            self.assertIn(required, flags)
            self.assertIn("platform-mock", flags)
            self.assertIn("--no-tests fail", command)
            self.assertEqual("--run-ignored only" in command, profile == "ci-sw-gpu")
        world_ui, = [step for step in steps if "minimal_plugins_registers_world_ui_3d_without_render_3d" in step]
        self.assertIn("matrix.suite == 'core'", world_ui)
        self.assertIn(
            "cargo nextest run --locked -p nara --test integration --no-default-features "
            "--features scene-3d,runtime-ui,scene-cooked "
            "-E 'test(=plugins::minimal_plugins_registers_world_ui_3d_without_render_3d)' --no-tests fail",
            world_ui,
        )

    def test_public_examples_declare_their_runtime_features(self):
        manifest = check_boundaries.tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
        examples = {example["name"]: example["required-features"] for example in manifest["example"]}
        for name, feature in (
            ("pbr_demo", "shader-reflect"),
            ("archipelago_stress", "serde"),
            ("tideport", "render-diagnostics"),
            ("character_physics_showcase", "render-diagnostics"),
        ):
            with self.subTest(example=name):
                self.assertIn(feature, examples[name])
        for feature in ("runtime-window", "render-3d", "world-3d"):
            self.assertFalse(any(edge.startswith("nara_test_support/") for edge in manifest["features"][feature]))

    def test_manifest_declares_the_dev_aliases_outside_shipping_profiles(self):
        with Path("Cargo.toml").open("rb") as manifest:
            features = check_boundaries.tomllib.load(manifest)["features"]
        for dimension in ("2d", "3d"):
            with self.subTest(dimension=dimension):
                self.assertTrue({"scene-cooked", "content"} <= set(features[dimension]))
                self.assertIn(dimension, features[f"full-{dimension}"])
                expected = {
                    f"full-{dimension}", f"nav-bake-{dimension}", "asset-image-import",
                    "asset-image-raster", "shader-wesl", "debug-hud", "ui-source",
                    "texture-gen", "geometry-gen",
                }
                if dimension == "3d":
                    expected.add("asset-hdr-import")
                self.assertEqual(set(features[f"dev-{dimension}"]), expected)
        check_boundaries.check_shipping_profile_features(features)

    def test_shipping_asset_bans_block_raster_and_hdr_authoring_decoders(self):
        for crate in ("zune-jpeg", "image-webp", "exr"):
            self.assertIsNotNone(check_boundaries.SHIPPING_ASSET_BANS.match(crate), crate)

    def test_narrative_boundaries_check_isolation_and_shipping_opt_in(self):
        with patch.object(check_boundaries, "packages", return_value={"nara_core", "nara_reflect"}) as graph:
            check_boundaries.check_narrative_boundaries()
        self.assertGreaterEqual(graph.call_count, 7)

    def test_reference_game_3d_defaults_to_desktop_only(self):
        with Path("reference-game-3d/Cargo.toml").open("rb") as manifest:
            features = check_boundaries.tomllib.load(manifest)["features"]
        self.assertEqual(features["default"], ["desktop"])
        self.assertEqual(features["desktop"], ["nara/full-3d"])
        self.assertEqual(set(features["debug-hud"]), {"desktop", "nara/debug-hud"})
        self.assertNotIn("debug-hud", features["default"])

    def test_rejects_direct_and_transitive_inclusions_in_each_shipping_profile(self):
        for dev_profile in ("dev-2d", "dev-3d", "dev-agent", "supervised-play"):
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
        for edges in ("normal,build", "normal,build,dev"):
            graph.assert_any_call(
                "-p", "nara", "--no-default-features", "--features", "headless,physics-2d",
                "--target", "all", edges=edges,
            )

    def test_rejects_presentation_input_and_cooked_dependencies(self):
        for package in ("wgpu", "winit", "nara_render_2d", "nara_post_process", "nara_window", "nara_input",
                        "nara_asset_npak", "ruzstd", "zstd", "zstd-safe", "zstd-sys"):
            with self.subTest(package=package):
                with patch.object(check_boundaries, "packages", return_value={"nara", "nara_physics2d", package}):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {package}$"):
                        check_boundaries.check_headless_physics_2d()


class PbrBoundaryTests(unittest.TestCase):
    def test_headless_interaction_checks_both_dimensions(self):
        runtime = {"nara", "nara_input", "nara_camera_rig", "nara_picking", "nara_render_2d", "nara_render_3d"}

        def packages_for_profile(*args, edges):
            if "schema-2d" in args or "schema-3d" in args:
                return {"nara_camera_rig", "nara_reflect"}
            return runtime

        with patch.object(check_boundaries, "packages", side_effect=packages_for_profile) as graph:
            check_boundaries.check_camera_and_picking_boundaries()
        for dimension in ("2d", "3d"):
            graph.assert_any_call(
                "-p", "nara", "--no-default-features", "--features",
                f"headless,camera-rig-{dimension},picking-{dimension}", "--target", "all",
                edges="normal,build",
            )
        for crate in ("nara_camera_rig", "nara_picking"):
            graph.assert_any_call("-p", crate, "--all-features", "--target", "all", edges="normal,build,dev")
            for forbidden in ("wgpu", "winit", "nara_pbr_shader", *(("nara_audio",) if crate == "nara_camera_rig" else ())):
                def packages(*args, edges):
                    if args[1] == crate and "--all-features" in args:
                        return {forbidden}
                    return packages_for_profile(*args, edges=edges)

                with self.subTest(crate=crate, forbidden=forbidden), patch.object(
                    check_boundaries, "packages", side_effect=packages,
                ):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_camera_and_picking_boundaries()

    def test_camera_schema_profiles_reject_runtime_dependencies(self):
        for profile in ("schema-2d", "schema-3d"):
            extra = ("nara_render_data_3d",) if profile == "schema-2d" else ()
            for dep in ("nara_render_2d", "nara_render_3d", "nara_render_frame", "nara_window",
                        "nara_input", "nara_app", "wgpu", "winit", "nara_audio", "nara_pbr_shader", *extra):
                def graph(*args, edges):
                    if args == ("-p", "nara_camera_rig", "--no-default-features", "--features", profile,
                                "--target", "all"):
                        self.assertEqual(edges, "normal,build")
                        return {dep}
                    if args[1] == "nara":
                        return {"nara_camera_rig", "nara_picking", "nara_input", "nara_render_2d", "nara_render_3d"}
                    return set()

                with self.subTest(profile=profile, dep=dep), patch.object(check_boundaries, "packages", side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {dep}$"):
                        check_boundaries.check_camera_and_picking_boundaries()

        for crate in ("nara_camera_rig", "nara_picking"):
            def graph_2d(*args, edges, target=crate):
                if args == ("-p", target, "--no-default-features", "--features", "2d", "--target", "all"):
                    return {target, "nara_render_data_3d"}
                if args[1] == "nara":
                    return {"nara_camera_rig", "nara_picking", "nara_input", "nara_render_2d", "nara_render_3d"}
                return set()

            with self.subTest(crate=crate), patch.object(check_boundaries, "packages", side_effect=graph_2d):
                with self.assertRaisesRegex(SystemExit, r"includes forbidden packages: nara_render_data_3d$"):
                    check_boundaries.check_camera_and_picking_boundaries()

    def test_core_rejects_retired_3d_features_and_pbr_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            core = Path(directory)
            manifest = core / "Cargo.toml"
            for name in ("material-3d", "scene-3d", "winit"):
                manifest.write_text(f"[features]\n{name} = []\n", encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, f"declares retired features: {name}"):
                    check_boundaries.check_pbr_ownership(core, core / "shaders")
            manifest.write_text("[features]\n", encoding="utf-8")
            shaders = core / "shaders" / "pbr"
            shaders.mkdir(parents=True)
            (shaders / "mesh.wesl").touch()
            with self.assertRaisesRegex(SystemExit, "belongs in nara_pbr_shader"):
                check_boundaries.check_pbr_ownership(core, core / "shaders")

    def test_pbr_rejects_renderer_and_ecs_dependencies_on_all_edges(self):
        for forbidden in ("wgpu", "winit", "nara_render_core", "nara_post_process", "nara_ecs", "bevy_ecs", "nara_scene"):
            with self.subTest(package=forbidden):
                def graph(*args, edges):
                    if args == ("-p", "nara_pbr_shader", "--all-features", "--target", "all"):
                        self.assertEqual(edges, "normal,build,dev")
                        return {"nara_pbr_shader", forbidden}
                    return set()

                with patch.object(check_boundaries, "packages", side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, rf"includes forbidden packages: {forbidden}$"):
                        check_boundaries.check_pbr_ownership()

    def test_shipping_wesl_check_walks_only_runtime_edges(self):
        with patch.object(check_boundaries, "packages", return_value={"nara", "wesl"}) as graph:
            with self.assertRaisesRegex(SystemExit, "includes forbidden packages: wesl"):
                check_boundaries.check_runtime_wesl("nara", "--features", "full-3d")
        graph.assert_called_once_with("-p", "nara", "--features", "full-3d", edges="normal")

    def test_stock_wasm_profiles_reject_runtime_shader_compilers(self):
        for profile in ("full-2d", "full-3d"):
            for compiler in ("naga", "nara_shader_build", "wesl"):
                with self.subTest(profile=profile, compiler=compiler), patch.object(
                    check_boundaries, "packages", return_value={"nara", "wgpu", compiler},
                ) as graph:
                    with self.assertRaisesRegex(SystemExit, f"includes forbidden packages: {compiler}$"):
                        check_boundaries.check_stock_wasm_shader_compilers(profile)
                    graph.assert_called_once_with(
                        "-p", "nara", "--target", "wasm32-unknown-unknown",
                        "--no-default-features", "--features", profile, edges="normal",
                    )


class Dev2dGraphTests(unittest.TestCase):
    runtime = {
        "nara": "dev-2d",
        "nara_render_2d": "sprite-render",
        "nara_physics2d": "",
        "nara_nav": "2d",
        "nara_nav_bake": "2d",
        "nara_audio": "device",
        "nara_input": "gamepad,replay",
        "nara_scene": "runtime",
        "nara_save": "",
        "nara_asset": "image-import",
        "nara_ui": "debug-hud,fret-source,wgpu",
        "nara_render_core": "debug-draw,gpu-timestamps,wgpu",
        "nara_window": "winit",
        "wesl": "",
    }

    @staticmethod
    def tree(runtime):
        return "\n".join(f"{name} v0.1.0|MIT|{features} (*)" for name, features in runtime.items())

    def test_requests_all_targets_for_bans_and_normal_edges_for_runtime(self):
        with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()) as packages, \
                patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(self.runtime)) as tree:
            check_boundaries.check_dev_2d()
        options = ("-p", "nara", "--no-default-features", "--features", "dev-2d")
        packages.assert_called_once_with(*options, "--target", "all", edges="normal,build")
        tree.assert_called_once_with(
            ["cargo", "tree", "--locked", "--color=never", "--edges", "normal",
             "--prefix", "none", "--format", "{p}|{l}|{f}", *options],
            text=True,
        )

    def test_dev_2d_rejects_nara_render_data_3d(self):
        with patch.object(
            check_boundaries, "packages", return_value=set(self.runtime.keys()) | {"nara_render_data_3d"},
        ):
            with self.assertRaisesRegex(SystemExit, r"includes forbidden packages: nara_render_data_3d$"):
                check_boundaries.check_dev_2d()


class Dev3dGraphTests(unittest.TestCase):
    runtime = {
        "nara": "dev-3d",
        "nara_world_3d": "",
        "nara_vfx_3d": "runtime,wgpu",
        "nara_physics3d": "",
        "nara_nav": "3d",
        "nara_nav_bake": "3d,physics-3d",
        "nara_audio": "device",
        "nara_input": "gamepad,replay",
        "nara_scene": "runtime",
        "nara_save": "",
        "nara_asset": "image-import",
        "nara_ui": "debug-hud,fret-source,wgpu",
        "nara_render_core": "debug-draw,gpu-timestamps,wgpu",
        "nara_window": "winit",
        "wesl": "",
    }

    @staticmethod
    def tree(runtime):
        return "\n".join(f"{name} v0.1.0|MIT|{features} (*)" for name, features in runtime.items())

    def test_requests_all_targets_for_bans_and_normal_edges_for_runtime(self):
        with patch.object(check_boundaries, "packages", return_value=self.runtime.keys()) as packages, \
                patch.object(check_boundaries.subprocess, "check_output", return_value=self.tree(self.runtime)) as tree:
            check_boundaries.check_dev_3d()
        options = ("-p", "nara", "--no-default-features", "--features", "dev-3d")
        packages.assert_called_once_with(*options, "--target", "all", edges="normal,build")
        tree.assert_called_once_with(
            ["cargo", "tree", "--locked", "--color=never", "--edges", "normal",
             "--prefix", "none", "--format", "{p}|{l}|{f}", *options],
            text=True,
        )

    def test_dev_2d_rejects_nara_render_data_3d(self):
        with patch.object(
            check_boundaries, "packages", return_value=set(self.runtime.keys()) | {"nara_render_data_3d"},
        ):
            with self.assertRaisesRegex(SystemExit, r"includes forbidden packages: nara_render_data_3d$"):
                check_boundaries.check_dev_2d()

    def test_rejects_authoring_packages_in_the_dev_graph(self):
        for package in (
            "nara_editor", "nara_editor_core", "nara_project",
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


class Dw10ShippingTests(unittest.TestCase):
    def test_shipping_matrix_and_bans(self):
        targets = set(check_boundaries.dw10_shipping_profiles())
        self.assertEqual(len(targets), 20)
        for arguments in targets:
            check_boundaries.check_dw10_shipping_graph({
                "profiling": {"default", "procmacros", "profiling-procmacros"},
                "wgpu": {"default"}, "rapier3d": {"default"},
            }, arguments)
            for package in (*check_boundaries.DW10_CRATES, "clap", "clap_complete", "clap_builder", "tracy-client", "rerun-sdk", "ffmpeg-sys-next",
                            "steamworks-sys", "eos-sdk", "tracing-tracy", "nara_video_decoder"):
                with self.subTest(arguments=arguments, package=package), self.assertRaisesRegex(SystemExit, package):
                    check_boundaries.check_dw10_shipping_graph({package: set()}, arguments)
        for target in ((), check_boundaries.WASM_TARGET):
            for game in ("reference-game", "reference-game-3d"):
                self.assertIn(("-p", f"nara-{game}", "--manifest-path", f"{game}/Cargo.toml",
                               "--no-default-features", "--features", "web" if target else "desktop", *target), targets)
            for profile in check_boundaries.SHIPPING_PROFILES:
                self.assertIn(("-p", "nara", *target, "--no-default-features", "--features", profile), targets)

    def test_resolved_feature_leaks(self):
        for name, feature in (*check_boundaries.DW10_FORBIDDEN_FEATURES, ("profiling", "profile-with-tracy")):
            with self.subTest(name=name, feature=feature), self.assertRaisesRegex(SystemExit, feature):
                check_boundaries.check_dw10_shipping_graph({name: {feature}}, ())

    def test_winit_direct_transitive_profiler(self):
        for features in (set(), {"timestamp-support"}, {"gpu-resource-stats"}):
            with patch.object(check_boundaries, "resolved_features", return_value={"nara_render_core": features}) as graph:
                if features:
                    with self.assertRaises(SystemExit):
                        check_boundaries.check_dw10_profiler_features()
                else:
                    check_boundaries.check_dw10_profiler_features()
                graph.assert_called_once_with("-p", "nara_render_host", "--no-default-features", "--features", "winit")

    def test_license_and_features_use_one_tree_per_profile(self):
        self.addCleanup(check_boundaries.resolved_rows.cache_clear)
        for license_expr in ("MIT OR Apache-2.0", "GPL-3.0-only", "MIT OR LGPL-2.1+", "(AGPL-3.0 AND BSD-2-Clause)"):
            with patch.object(subprocess, "check_output", return_value=(
                f"a v1|MIT|default\na v2|{license_expr}|extra (*)\n"
            )) as tree:
                check_boundaries.resolved_rows.cache_clear()
                self.assertEqual(check_boundaries.resolved_features(), {"a": {"default", "extra"}})
                if "GPL" in license_expr:
                    with self.assertRaisesRegex(SystemExit, "a v2"):
                        check_boundaries.check_dw10_shipping_licenses(())
                else:
                    check_boundaries.check_dw10_shipping_licenses(())
                tree.assert_called_once()
                self.assertIn("{p}|{l}|{f}", tree.call_args.args[0])


class Dw10IsolationTests(unittest.TestCase):
    def test_pure_owners_and_network(self):
        edges = {"nara_platform": ["nara_net", "nara_save", "libloading"],
                 "nara_net": ["nara_platform"], "nara_app": ["nara_platform"],
                 "nara_video_render": ["nara_render_2d", "nara_render_3d", "nara_world_3d"]}
        for owner in ("nara_telemetry", "nara_video", "nara_platform"):
            edges.setdefault(owner, []).extend(["wgpu", "wgpu-core", "winit", "web-sys"])
        with patch.object(check_boundaries, "packages", return_value={"thiserror"}):
            check_boundaries.check_dw10_core_isolation()
        for owner, dependencies in edges.items():
            for dep in dependencies:
                def graph(flag, name, *args, edges):
                    self.assertEqual((args, edges), (("--all-features", "--target", "all"), "normal,build"))
                    return {dep} if name == owner else set()
                with self.subTest(owner=owner, dep=dep), patch.object(check_boundaries, "packages", graph), self.assertRaisesRegex(SystemExit, dep):
                    check_boundaries.check_dw10_core_isolation()

    def test_web_targets(self):
        valid = [set(), {"nara_video_web", "web-sys"}, set()]
        with patch.object(check_boundaries, "packages", side_effect=valid) as packages:
            check_boundaries.check_dw10_video_web_targets()
            self.assertIn("wasm32-unknown-unknown", packages.call_args_list[1].args)
        for index, bad in [(0, {"nara_video_web"}), (0, {"web-sys"}), (1, {"web-sys"}), (2, {"js-sys"})]:
            graphs = valid.copy()
            graphs[index] = bad
            with patch.object(check_boundaries, "packages", side_effect=graphs), self.assertRaises(SystemExit):
                check_boundaries.check_dw10_video_web_targets()


class Dw10ManifestTests(unittest.TestCase):
    root = Path(__file__).resolve().parents[1]

    def mutation(self, relative, change):
        original = Path.read_text
        def read(path, *args, **kwargs):
            text = original(path, *args, **kwargs)
            return change(text) if path == self.root / relative else text
        return patch.object(Path, "read_text", read)

    def test_manifest_and_lockfile_mutations(self):
        check_boundaries.check_dw10_workspace_manifests(self.root)
        def rejected(path, mutation, regex):
            with self.subTest(path=path, regex=regex), self.mutation(path, mutation), self.assertRaisesRegex(SystemExit, regex):
                check_boundaries.check_dw10_workspace_manifests(self.root)
        rejected("Cargo.toml", lambda s: s.replace("[workspace.dependencies]", '[workspace.dependencies]\nstore = {package="steamworks", version="1"}'), "steamworks")
        for lock in check_boundaries.LOCKFILES:
            rejected(lock, lambda s: s + '\n[[package]]\nname="ffmpeg-next"\n', "ffmpeg-next")
        for owner, dep in [("nara_platform", "nara_net"), ("nara_net", "nara_platform"),
                           ("nara_video", "nara_core"), ("nara_telemetry", "nara_ecs"), ("nara_app", "eos-sdk-sys")]:
            rejected(f"crates/{owner}/Cargo.toml", lambda s: s + f'\n[target."cfg(test)".dev-dependencies]\nstore = {{package="{dep}"}}\n', dep)
        for kind in ("dylib", "cdylib"):
            rejected("crates/nara_platform/Cargo.toml", lambda s: s + f'\n[lib]\ncrate-type=["{kind}"]\n', "dynamic")
        for owner in check_boundaries.DW10_CRATES:
            rejected(f"crates/{owner}/src/lib.rs", lambda s: s.replace("#![forbid", "// #![forbid"), "unsafe_code")
        rejected("crates/nara_cli/capture_args/src/lib.rs", lambda s: s + "\n#[cfg(web_sys_unstable_apis)]", "unstable")
        rejected("crates/nara_video_web/src/lib.rs", lambda s: s + "\n#[cfg(web_sys_unstable_apis)]", "unstable")

    def test_asset_core_has_no_reflection_dependency(self):
        def manifest(relative):
            return check_boundaries.tomllib.loads((self.root / relative).read_text(encoding="utf-8"))

        inherited = manifest("Cargo.toml")["workspace"]["dependencies"]
        core = manifest("crates/nara_asset_core/Cargo.toml")
        self.assertNotIn("nara_reflect", set(check_boundaries.dw10_dependencies(core, inherited)))

    def test_real_dag_counterexamples_in_memory(self):
        # Two optional hops above the CLI restore the depth-18 negative cases without
        # extending the required graph or changing the real workspace manifests.
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        members = list(check_boundaries.workspace_members(self.root))
        for name, target in (("hop1", "nara_cli"), ("hop2", "hop1")):
            path = Path(temporary.name) / name / "Cargo.toml"
            path.parent.mkdir()
            path.write_text(f'[package]\nname="{name}"\n[dependencies.{target}]\noptional=true\n', encoding="utf-8")
            members.append((path.parent, name, path.parent / "src"))

        for owner, dep, optional, error in (
            ("core", "telemetry", True, "Full DAG depth 18"), ("ecs", "telemetry", True, "Full DAG depth 18"),
            ("telemetry", "core", False, "Full DAG depth 18"), ("cook", "video_render", False, "Required DAG depth 8"),
            ("asset_formats", "asset_npak", False, "Required DAG depth 8"), ("app", "platform", True, "cycle"),
            ("asset_npak", "asset_formats", False, "cycle"), ("window", "render_host", False, "cycle"),
        ):
            def change(source):
                if owner == "asset_formats":
                    return source.replace("nara_asset_npak = { workspace = true, optional = true }", "nara_asset_npak.workspace = true")
                return source + f'\n[dependencies.dw10_test]\npackage="nara_{dep}"\noptional={str(optional).lower()}\n'
            with self.subTest(owner=owner, dep=dep), self.mutation(f"crates/nara_{owner}/Cargo.toml", change), ExitStack() as stack:
                if error.startswith("Full DAG"):
                    stack.enter_context(patch.object(check_boundaries, "workspace_members", return_value=members))
                with self.assertRaisesRegex(SystemExit, error):
                    check_boundaries.check_workspace_dag_health(self.root)


class Dw10NextestTests(unittest.TestCase):
    def test_merged_gpu_cases_are_excluded_from_fast(self):
        root = Path.cwd()
        profiles = check_boundaries.tomllib.loads((root / ".config/nextest.toml").read_text())["profile"]
        lines = profiles["fast"]["default-filter"].splitlines()
        rules = [line for line in lines if "binary_id(" in line]
        for path, binary in (
            ("tests/dw10_cross_track.rs", "nara::dw10_cross_track"),
            ("crates/nara_video_render/tests/video.rs", "nara_video_render::video"),
            ("crates/nara_ui/tests/frame_image.rs", "nara_ui::frame_image"),
            ("crates/nara_editor/src/lib.rs", "nara_editor"),
            ("crates/nara_editor/tests/integration/main.rs", "nara_editor::integration"),
        ):
            cases = list(check_boundaries.rust_test_cases(root / path, binary))
            self.assertTrue(cases, path)
            for _, name, _, gpu, _ in cases:
                with self.subTest(binary=binary, test=name):
                    self.assertEqual(any(check_boundaries.gpu_rule_matches(rule, binary, name)
                                         for rule in rules), gpu)

    def test_staged_binaries_have_exact_gpu_coverage(self):
        profiles = check_boundaries.tomllib.loads(Path(".config/nextest.toml").read_text())["profile"]
        filters = [profiles["fast"]["default-filter"]]
        for profile, group in (("default", "gpu"), ("ci-sw-gpu", "gpu-sw")):
            filters.append(next(item["filter"] for item in profiles[profile]["overrides"] if item["test-group"] == group))
        for expression in filters:
            rules = [line for line in expression.splitlines() if "dw10_cross_track" in line or "nara_video_render" in line]
            for binary, test in (("nara::dw10_cross_track", "video_gpu::upload"), ("nara_video_render", "gpu::test"),
                                 ("nara_video_render::integration", "video_gpu::upload"), ("nara_video_render::gpu", "upload")):
                self.assertTrue(any(check_boundaries.gpu_rule_matches(line, binary, test) for line in rules))
                self.assertFalse(any(check_boundaries.gpu_rule_matches(line, binary + "_cpu", test) for line in rules))
            self.assertFalse(any(check_boundaries.gpu_rule_matches(line, "nara::dw10_cross_track", "cloud::cas") for line in rules))
        with self.assertRaises(SystemExit):
            check_boundaries.gpu_selector_ids("binary_id(/.*/)")


class Dw10FrozenTests(unittest.TestCase):
    def test_lf_equivalence_size_and_content(self):
        original = check_boundaries.MCP_SCHEMA.read_bytes().replace(b"\r\n", b"\n")
        for data in (original, original.replace(b"\n", b"\r\n")):
            with patch.object(Path, "read_bytes", return_value=data):
                check_boundaries.check_dw10_frozen_sources()
        for missing in (b"sprite_slice", b"aseprite_slices"):
            with patch.object(Path, "read_bytes", return_value=original.replace(missing, b"")), self.assertRaisesRegex(SystemExit, "Aseprite"):
                check_boundaries.check_dw10_frozen_sources()
        data = b"x" * check_boundaries.MCP_SCHEMA_MAX_BYTES
        with patch.object(Path, "read_bytes", return_value=data), self.assertRaisesRegex(SystemExit, "16384"):
            check_boundaries.check_dw10_frozen_sources()
        with patch.object(Path, "read_bytes", return_value=b'"offline live ui_preview"'), self.assertRaisesRegex(SystemExit, "live"):
            check_boundaries.check_dw10_frozen_sources()
        with patch.object(check_boundaries, "read_rust_sources", return_value={"lib": "x\n" * 1501}), self.assertRaisesRegex(SystemExit, "1,500"):
            check_boundaries.check_dw10_frozen_sources()


class GameplayBoundaryTests(unittest.TestCase):
    def test_production_and_dev_dependencies_are_independent(self):
        def manifest(path):
            return check_boundaries.tomllib.loads(Path(path).read_text(encoding="utf-8"))

        workspace = manifest("Cargo.toml")
        path = "crates/nara_gameplay/Cargo.toml"
        check_boundaries.check_gameplay_manifest(manifest(path), workspace)
        for section, key in (("dependencies", "nara_input"), ("build-dependencies", "nara_save"),
                             ("dev-dependencies", "nara_net"), ("dev-dependencies", "nara_narrative"),
                             ("target", "cfg(windows)"), ("dependencies", "ron"), ("features", "default")):
            mutated = manifest(path)
            mutated.setdefault(section, {})[key] = {"workspace": True}
            with self.subTest(section=section, key=key), self.assertRaisesRegex(SystemExit, "G1"):
                check_boundaries.check_gameplay_manifest(mutated, workspace)
        for profile in ("dev-2d", "dev-3d", "headless", "default"):
            mutated = manifest("Cargo.toml")
            mutated["features"][profile].append("gameplay")
            with self.subTest(profile=profile), self.assertRaisesRegex(SystemExit, "G1"):
                check_boundaries.check_gameplay_manifest(manifest(path), mutated)
        mutated = manifest("Cargo.toml")
        mutated["features"]["dev-2d"].append("indirect")
        mutated["features"]["indirect"] = ["gameplay"]
        with self.assertRaisesRegex(SystemExit, "G1"):
            check_boundaries.check_gameplay_manifest(manifest(path), mutated)
        workspace["workspace"]["dependencies"]["nara_save"]["package"] = "nara_net"
        with self.assertRaisesRegex(SystemExit, "remapped"):
            check_boundaries.check_gameplay_manifest(manifest(path), workspace)

    def test_forbid_is_first_and_unconditional(self):
        attr = "#![forbid(unsafe_code)]"
        check_boundaries.check_gameplay_safety("/* doc */\n" + attr)
        for source in ("// " + attr, 'const S: &str = "' + attr + '";', "#![deny(unsafe_code)]",
                       "#![cfg_attr(test, forbid(unsafe_code))]", "#![cfg(unix)]" + attr):
            with self.subTest(source=source), self.assertRaisesRegex(SystemExit, "G2"):
                check_boundaries.check_gameplay_safety(source)

    def test_forbid_follows_explicit_library_root(self):
        crate = Path("crates/nara_gameplay")
        read = Path.read_text

        def changed(path, *args, **kwargs):
            if path == crate / "entry.rs":
                return "#![deny(unsafe_code)]"
            text = read(path, *args, **kwargs)
            if path == crate / "Cargo.toml":
                return text + '\n[lib]\npath = "entry.rs"\n'
            return text

        with patch.object(Path, "read_text", changed), self.assertRaisesRegex(SystemExit, "G2"):
            check_boundaries.check_gameplay_boundaries()

    @staticmethod
    def graph(*args, **kwargs):
        features = set(args[args.index("--features") + 1].split(",")) if "--features" in args else set()
        if args[:2] == ("-p", "nara_gameplay"):
            return {"nara_gameplay": features}
        if "gameplay" in features:
            if args[1] in ("nara_cook", "nara_project", "nara_cli"):
                return {"nara_gameplay": {"cook"}}
            grid = {"hodox-grid": set()} if "full-2d" in features else {}
            return {"nara": features, "nara_gameplay": {"runtime"}, **grid}
        return {}

    def assert_graph_rejected(self, args, mutation, gate):
        def graph(*request, **kwargs):
            return mutation if request == args else self.graph(*request)
        with self.subTest(args=args, mutation=mutation), patch.object(check_boundaries, "resolved_features", graph):
            with self.assertRaisesRegex(SystemExit, gate):
                check_boundaries.check_gameplay_graphs()

    def test_stock_and_navigation_profiles(self):
        stock = list(check_boundaries.dw10_shipping_profiles())
        self.assertEqual(len(stock), 20)
        for target in ((), check_boundaries.WASM_TARGET):
            for nav in ("nav-2d", "nav-3d"):
                stock.append(("-p", "nara", *target, "--no-default-features", "--features", nav))
        for args in stock:
            for leak in ({"nara_gameplay": set()}, {"nara": {"gameplay"}}):
                self.assert_graph_rejected(args, leak, "G3")

    def test_positive_profiles_distinguish_gameplay_from_rendering(self):
        with patch.object(check_boundaries, "resolved_features", self.graph):
            check_boundaries.check_gameplay_graphs()
        for target in ((), check_boundaries.WASM_TARGET):
            for features in ("", "runtime", "runtime,rollback"):
                args = ("-p", "nara_gameplay", *target, "--no-default-features")
                if features:
                    args += ("--features", features)
                self.assert_graph_rejected(args, {**self.graph(*args), "nara_reflect": {"serde"}}, "G4")
                enabled = self.graph(*args)["nara_gameplay"]
                self.assert_graph_rejected(args, {"nara_gameplay": enabled | {"serde"}}, "G4")
                for dep in ("wgpu", "winit", "web-sys", "nara_input", "nara_net", "nara_narrative", "ron", "nara_editor"):
                    self.assert_graph_rejected(args, {**self.graph(*args), dep: set()}, "G4")
            for profile in ("headless", "full-2d", "full-3d"):
                args = ("-p", "nara", *target, "--no-default-features", "--features", f"{profile},gameplay")
                for leak in ({"ron": set()}, {"nara_gameplay": {"cook"}}, {"nara": set()}):
                    self.assert_graph_rejected(args, {**self.graph(*args), **leak}, "G4")
                self.assert_graph_rejected(args, {**self.graph(*args), "nara_gameplay": {"runtime", "serde"}}, "G4")
                if profile == "headless":
                    continue
                for leak in ({"nara_window": {"supervised-play"}}, {"nara_render_core": {"debug-draw"}},
                             {"nara_asset": {"authoring"}}, {"wesl": set()}, {"wgsl-parse": set()}):
                    self.assert_graph_rejected(args, {**self.graph(*args), **leak}, "G4")
                if profile == "full-2d":
                    self.assert_graph_rejected(args, {**self.graph(*args), "nara_vfx_3d": set()}, "G4")
                if target == check_boundaries.WASM_TARGET:
                    for compiler in ("naga", "nara_shader_build"):
                        self.assert_graph_rejected(args, {**self.graph(*args), compiler: set()}, "G4")

    def test_project_and_cli_forward_only_opted_in_gameplay_cook(self):
        for package in ("nara_project", "nara_cli"):
            default = ("-p", package)
            for leak in ({"nara_gameplay": set()}, {package: {"gameplay"}}):
                self.assert_graph_rejected(default, leak, "G5")
            for flags in ((), ("--no-default-features",)):
                args = (*default, *flags, "--features", "gameplay")
                for graph in ({}, {"nara_gameplay": {"authoring"}}, {"nara_gameplay": {"cook", "runtime"}}):
                    self.assert_graph_rejected(args, graph, "G5")

    def test_cook_requires_explicit_opt_in_without_runtime(self):
        for profile in ("default", "delivery", "2d", "3d", "schema-2d", "schema-3d", "2d,gameplay", "3d,gameplay"):
            args = ("-p", "nara_cook")
            if profile != "default":
                args += ("--no-default-features", "--features", profile)
            if "gameplay" in profile:
                self.assert_graph_rejected(args, {}, "G5")
                self.assert_graph_rejected(args, {"nara_gameplay": {"runtime", "cook"}}, "G5")
            else:
                self.assert_graph_rejected(args, {"nara_gameplay": set()}, "G5")

    def test_asset_kind_suffix_and_adr(self):
        rules = check_boundaries.ASSET_CLASSIFICATION
        kind = rules.with_name("kind.rs")
        adr = check_boundaries.GAMEPLAY_ADR
        read = Path.read_text
        check_boundaries.check_gameplay_sources()
        for path, old, new in (
            (kind, "Self::Gameplay => 38,", "Self::Gameplay => 39,"),
            (kind, "Self::ComputeShader => 40,", "Self::ComputeShader => 39,"),
            (kind, "40 => Some(Self::ComputeShader),", "40 => Some(Self::Video),"),
            (kind, '"compute_shader" => Self::ComputeShader', '"compute" => Self::ComputeShader'),
            (kind, "Self::Spine2d => 41,", "Self::Spine2d => 39,"),
            (kind, "41 => Some(Self::Spine2d),", "41 => Some(Self::Video),"),
            (kind, '"spine2d" => Self::Spine2d', '"spine" => Self::Spine2d'),
            (kind, "1u64 << 63", "1u64 << 1"),
            (kind, "tag & CUSTOM_TAG_BIT != 0", "tag == 39 || tag & CUSTOM_TAG_BIT != 0"),
            (kind, "38 => Some(Self::Gameplay),", "38 => Some(Self::Video),"),
            (kind, "38 => Some(Self::Gameplay),", "40 | 38 => Some(Self::Gameplay),"),
            (kind, "38 => Some(Self::Gameplay),", "38..=39 => Some(Self::Gameplay),"),
            (kind, "38 => Some(Self::Gameplay),", "38 if tag == 38 => Some(Self::Gameplay),"),
            (kind, "_ => Self::custom_raw(tag)", "39 => Some(Self::Video), _ => Self::custom_raw(tag)"),
            (kind, '"gameplay" => Self::Gameplay', '"gp" => Self::Gameplay'),
            (rules, '"ai.ron"', '"gameplay.ron"'),
            (rules, "Imported(Gameplay), RequireCooked", "Imported(Gameplay), Inherit"),
            (adr, "# ADR-019", "x\n" * 151),
        ):
            def changed(p, *args, **kwargs):
                text = read(p, *args, **kwargs)
                return text.replace(old, new) if p == path else text
            with self.subTest(old=old), patch.object(Path, "read_text", changed), self.assertRaisesRegex(SystemExit, "G6"):
                check_boundaries.check_gameplay_sources()
        with patch.object(Path, "is_file", return_value=False), self.assertRaisesRegex(SystemExit, "ADR-019"):
            check_boundaries.check_gameplay_sources()
        original = Path.read_bytes
        with patch.object(Path, "read_bytes", lambda p: original(p) + (b" " if p == Path("src/lib.rs") else b"")):
            with self.assertRaisesRegex(SystemExit, "root src"):
                check_boundaries.check_gameplay_sources()

    def test_lock_identity_includes_source_and_checksum_and_ignores_local_packages(self):
        for path in check_boundaries.LOCKFILES:
            entries = check_boundaries.tomllib.loads(Path(path).read_text(encoding="utf-8"))["package"]
            check_boundaries.check_gameplay_lock(path, [*reversed(entries), {"name": "local"}])
            package = next(p for p in entries if "checksum" in p and p["name"] != "wgpu")
            for field in ("name", "version", "source", "checksum"):
                with self.subTest(path=path, field=field), patch.dict(package, {field: "changed"}):
                    with self.assertRaisesRegex(SystemExit, "G7"):
                        check_boundaries.check_gameplay_lock(path, entries)
            wgpu = next(p for p in entries if p["name"] == "wgpu")
            with self.assertRaisesRegex(SystemExit, "wgpu"):
                check_boundaries.check_gameplay_lock(path, [*entries, wgpu])

    def test_adr021_gate_g6_bans_subsetters_and_woff2_in_shipping(self):
        for pkg in ("skera", "write-fonts", "woff", "woff2", "woff2-patched"):
            with self.subTest(pkg=pkg), self.assertRaisesRegex(SystemExit, pkg):
                check_boundaries.check_dependency_bans("nara", {pkg}, check_boundaries.SHIPPING_BANS, ("full-2d",))


if __name__ == "__main__":
    unittest.main()
