"""Regression tests for the shared temporal rendering boundaries."""
import json
import unittest
from pathlib import Path
from unittest.mock import patch

from ci import check_boundaries as checks


class TemporalBoundaryTests(unittest.TestCase):
    def test_native_module_requires_both_guards(self):
        forbid = '#![forbid(unsafe_code)]'
        native = '#[cfg(not(target_family = "wasm"))]'
        declaration = 'pub mod external_upscaler;'
        for source, error in (
            (f'// {forbid}\n{native} {declaration}', 'unconditional'),
            (f'#[cfg(test)] {forbid} {native} {declaration}', 'unconditional'),
            (f'{forbid} /* {native} */ {declaration}', 'native-only'),
            (f'{forbid} {native} {declaration} {declaration}', 'native-only'),
        ):
            with self.subTest(source=source), patch.object(Path, 'read_text', return_value=source):
                with self.assertRaisesRegex(SystemExit, error):
                    checks.check_temporal_boundaries()

    def test_adapter_receives_only_engine_owned_encoding_resources(self):
        lib = Path('crates/nara_post_process_3d/src/lib.rs').read_text(encoding='utf-8')
        for ty in ('wgpu::Queue', 'RenderPassContext', 'GpuContext', 'ImageProducerContext'):
            with self.subTest(ty=ty), patch.object(Path, 'read_text', side_effect=[lib, f'trait ExternalUpscalerBackend {{ fn encode(q: &{ty}); }}']):
                with self.assertRaisesRegex(SystemExit, 'must not expose'):
                    checks.check_temporal_boundaries()

    def test_cpu_crates_exclude_gpu_dependencies_on_every_target(self):
        for owner in ('nara_render_frame', 'nara_render_settings', 'nara_render_data_3d'):
            for dep in ('wgpu', 'wgpu-hal', 'winit'):
                def graph(*args, edges):
                    self.assertEqual(edges, 'normal,build,dev')
                    self.assertEqual(args[2:], ('--all-features', '--target', 'all'))
                    return {dep} if args[1] == owner else set()

                with self.subTest(owner=owner, dep=dep), patch.object(checks, 'packages', side_effect=graph):
                    with self.assertRaisesRegex(SystemExit, dep):
                        checks.check_temporal_boundaries()

    def test_reverse_edges_include_dev_and_build_graphs(self):
        for dep in ('nara_render_3d', 'nara_post_process_3d'):
            with self.subTest(dep=dep), patch.object(checks, 'packages', return_value={dep}):
                with self.assertRaisesRegex(SystemExit, dep):
                    checks.check_render_core_host_isolation()

    def test_upscaler_sdks_are_banned_from_shipping_and_every_lock(self):
        for name in ('dlss', 'nvidia-ngx-sys', 'objc2-metal-fx', 'MetalFX', 'fidelityfx',
                     'amd_fidelity_fx_sys', 'fsr-sys', 'fsr_sys', 'fsr2-sys', 'nvngx-sys', 'streamline', 'wgpu-dlss3',
                     'xess', 'intel-xess-sys', 'xess-sys', 'ffx-fsr2-api', 'amd-fsr3-api',
                     'streamline-sys', 'nv-streamline'):
            with self.subTest(name=name):
                with self.assertRaisesRegex(SystemExit, name):
                    checks.check_dependency_bans('nara', {name}, checks.SHIPPING_BANS, ('full-3d',))
                with self.assertRaisesRegex(SystemExit, name):
                    self.check_metadata(name)
                for lock in checks.LOCKFILES:
                    with self.assertRaisesRegex(SystemExit, name):
                        checks.check_registry_identities(lock, [{'name': name}])
        self.assertIsNone(checks.UPSCALER_SDK.match('streamlined'))

    def test_renamed_optional_sdk_cannot_enter_workspace_metadata(self):
        dep = {'name': 'dlss-sys', 'rename': 'optional_backend', 'optional': True}
        metadata = {'packages': [{'name': 'app', 'dependencies': [dep]}]}
        with patch.object(checks.subprocess, 'check_output', return_value=json.dumps(metadata)):
            with self.assertRaisesRegex(SystemExit, 'dlss-sys'):
                checks.check_workspace_manifests()

    def check_metadata(self, name):
        data = {'packages': [{'name': 'app', 'dependencies': [{'name': name}]}]}
        with patch.object(checks.subprocess, 'check_output', return_value=json.dumps(data)), patch.object(
                checks, 'check_tool_targets'), patch.object(checks, 'check_ecs_dependencies'):
            checks.check_workspace_manifests()

    def test_unrelated_names_pass_all_layers(self):
        for name in ('streamline-utils', 'nginx-ngx-http'):
            self.check_metadata(name)
            checks.check_dependency_bans('nara', {name}, checks.SHIPPING_BANS, ('full-3d',))
            for lock in checks.LOCKFILES:
                entries = checks.tomllib.loads(Path(lock).read_text(encoding='utf-8'))['package']
                checks.check_registry_identities(lock, entries + [{'name': name}])

    def test_documented_native_module_and_nested_frame_resources(self):
        lib = '#![forbid(unsafe_code)] #[cfg(not(target_family = "wasm"))] #[doc = "native"] pub mod external_upscaler;'
        adapter = ('struct Queue; trait Private { fn prepare(q: Queue); } '
                   'pub trait ExternalUpscalerBackend {fn encode(frame: Frame);}')
        with patch.object(Path, 'read_text', side_effect=[lib, adapter, '', '', lib]), patch.object(checks, 'check_dependencies'):
            checks.check_temporal_boundaries()
        for ty in ('GpuContext', 'ImageProducerContext', 'wgpu::Queue', 'RenderPassContext'):
            with patch.object(Path, 'rglob', return_value=[Path('frame.rs')]), patch.object(
                    Path, 'read_text', side_effect=[lib, adapter, 'struct Frame { inner: ' + ty + ' }']):
                with self.assertRaisesRegex(SystemExit, 'must not expose'):
                    checks.check_temporal_boundaries()

    def test_core_dispatcher_and_aliased_queue_are_covered(self):
        for source in (
            'trait NativeReconstructionDispatcher { fn prepare(gpu: &GpuContext); }',
            'use wgpu::Queue as Submit; struct ExternalUpscalerFrame { queue: Submit }',
            'impl ExternalUpscalerRegistry { pub fn expose() -> ImageProducerContext {} }',
            'type DeviceRef = GpuContext; struct ReconstructionContext { gpu: DeviceRef }',
        ):
            with self.subTest(source=source), patch.object(Path, 'read_text', return_value=source):
                with self.assertRaisesRegex(SystemExit, 'must not expose'):
                    checks.check_adapter_signatures([Path('adapter.rs')])

    def test_every_lock_requires_one_exact_registry_wgpu(self):
        for lock in checks.LOCKFILES:
            entries = checks.tomllib.loads(Path(lock).read_text(encoding='utf-8'))['package']
            checks.check_registry_identities(lock, entries)
            others = [p for p in entries if p['name'] != 'wgpu']
            wgpu = next(p for p in entries if p['name'] == 'wgpu')
            self.assertEqual((wgpu['version'], wgpu['source']), ('30.0.2', checks.REGISTRY_SOURCE))
            for replacements in ([], [wgpu, wgpu], [dict(wgpu, version='30.0.1')], [dict(wgpu, source=None)]):
                with self.subTest(lock=lock, replacements=replacements), self.assertRaisesRegex(SystemExit, 'wgpu'):
                    checks.check_registry_identities(lock, others + replacements)
