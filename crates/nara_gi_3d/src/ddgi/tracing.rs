#[cfg(all(test, not(target_family = "wasm")))]
use super::{UPDATE_ENTRIES, shader};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DdgiTracingBackend {
    HardwareRayQuery {
        instance_count: u32,
        blas_count: u32,
    },
    ScreenAndProxyFallback {
        reason: &'static str,
    },
}

#[derive(Clone, Copy)]
struct PublishedBackend {
    target: super::RenderTarget,
    stamp: super::RenderPresentationStamp,
    ambient_only: bool,
    backend: DdgiTracingBackend,
}

/// Backend of the last submitted DDGI resolve. Probe updates take precedence over
/// ambient diagnostics on the same target and submission. Clones share world-local status.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct DdgiRuntimeStatus(crate::tracing::Status<PublishedBackend>);

impl DdgiRuntimeStatus {
    /// None until a view has submitted a resolve, including fallback.
    pub fn backend(&self) -> Option<DdgiTracingBackend> {
        self.0.lock().map(|sample| sample.backend)
    }

    pub(super) fn publish(
        &self,
        target: super::RenderTarget,
        stamp: super::RenderPresentationStamp,
        ambient_only: bool,
        backend: DdgiTracingBackend,
    ) {
        let mut published = self.0.lock();
        if ambient_only
            && published.is_some_and(|previous| {
                previous.target == target && previous.stamp == stamp && !previous.ambient_only
            })
        {
            return;
        }
        *published = Some(PublishedBackend {
            target,
            stamp,
            ambient_only,
            backend,
        });
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn hardware_update_preserves_the_probe_abi_and_lowers_on_metal() {
    use wgpu::naga::{
        self, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let source = shader::DDGI_UPDATE_RT();
    let module = naga::front::wgsl::parse_str(source).unwrap();
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    assert_eq!(module.entry_points.len(), 1);
    assert_eq!(module.entry_points[0].workgroup_size, [64, 1, 1]);
    let mut bindings = 0;
    for (handle, var) in module.global_variables.iter() {
        let Some(binding) = var.binding else { continue };
        assert!(!info.get_entry_point(0)[handle].is_empty());
        bindings += 1;
        let ty = &module.types[var.ty].inner;
        match (binding.group, binding.binding) {
            (0, slot) => assert_eq!(UPDATE_ENTRIES[slot as usize].binding, slot),
            (1, 0) => assert!(matches!(
                ty,
                TypeInner::AccelerationStructure {
                    vertex_return: false
                }
            )),
            (1, 1) => assert!(matches!(ty, TypeInner::Array { stride: 64, .. })),
            _ => panic!("unexpected RT binding {binding:?}"),
        }
    }
    assert_eq!(bindings, UPDATE_ENTRIES.len() + 2);

    #[cfg(target_os = "macos")]
    {
        use naga::back::msl;
        let mut resources = msl::EntryPointResources {
            sizes_buffer: Some(4),
            ..Default::default()
        };
        for binding in module
            .global_variables
            .iter()
            .filter_map(|(_, v)| v.binding)
        {
            let mut target = msl::BindTarget::default();
            match (binding.group, binding.binding) {
                (0, 0) => target.buffer = Some(0),
                (0, 8) => target.buffer = Some(1),
                (1, slot) => target.buffer = Some(2 + slot as u8),
                (_, slot) => target.texture = Some(slot as u8),
            }
            resources.resources.insert(binding, target);
        }
        let options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            per_entry_point_map: [("main".into(), resources)].into(),
            ..Default::default()
        };
        let (_, translation) =
            msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        translation.entry_point_names[0].as_ref().unwrap();
    }
}
