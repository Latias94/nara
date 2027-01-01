//! Configure a retained screen or world surface and typed bindings before the first extraction.
use crate::{
    Extent2d, Ui, UiDocument, UiId, UiSurfaceMode,
    binding::{UiBindable, UiBindingAppExt, UiDataSource, UiLivePreviewMode},
};
use nara_app::{App, PluginError};
use nara_core::{Mat4, Vec2};
use nara_ecs::{Component, Entity, Resource, bevy_ecs::component::Mutable};
use nara_render_core::RenderTarget;

type Install = Box<dyn FnOnce(&mut App, UiId, &str, UiLivePreviewMode) -> Result<(), PluginError>>;

/// A typed source whose target UI identity is supplied at installation.
pub struct UiBinding {
    prefix: String,
    fields: Option<fn() -> Vec<std::borrow::Cow<'static, str>>>,
    install: Install,
}
impl UiBinding {
    /// Bind a list extern to all projected world markers on this surface's target.
    pub fn world_hud(path: impl Into<String>) -> Self {
        Self {
            prefix: path.into(),
            fields: None,
            install: Box::new(|app, id, path, _| app.bind_world_hud(id, path).map(drop)),
        }
    }

    /// Bind only the specified camera's views and claim the whole surface target.
    pub fn world_hud_for_camera(path: impl Into<String>, camera: Entity) -> Self {
        Self {
            prefix: path.into(),
            fields: None,
            install: Box::new(move |app, id, path, _| {
                app.bind_world_hud_for_camera(id, path, camera).map(drop)
            }),
        }
    }

    pub fn resource<R: Resource<Mutability = Mutable> + UiBindable>(
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            fields: Some(R::ui_fields),
            install: Box::new(move |app, id, prefix, mode| {
                app.bind_ui_resource_with_mode::<R>(id, prefix, mode)
                    .map(drop)
            }),
        }
    }
    pub fn component<C: Component<Mutability = Mutable> + UiBindable>(
        entity: Entity,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            fields: Some(C::ui_fields),
            install: Box::new(move |app, id, prefix, mode| {
                app.bind_ui_component_with_mode::<C>(id, entity, prefix, mode)
                    .map(drop)
            }),
        }
    }
}

#[must_use]
pub struct UiMount {
    id: UiId,
    document: UiDocument,
    mode: UiSurfaceMode,
    bindings: Vec<UiBinding>,
    source: UiDataSource,
    preview: UiLivePreviewMode,
    layer: i32,
}
impl UiMount {
    pub fn new(document: UiDocument, mode: UiSurfaceMode) -> Self {
        Self {
            id: UiId::allocate(),
            document,
            mode,
            bindings: Vec::new(),
            source: Default::default(),
            preview: Default::default(),
            layer: 0,
        }
    }
    pub fn screen(document: UiDocument) -> Self {
        Self::new(
            document,
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        )
    }
    /// For an entity-driven transform transfer the returned ID to `WorldUiMount::from_ui_id`.
    pub fn world(
        document: UiDocument,
        transform: Mat4,
        size_meters: Vec2,
        resolution: Extent2d,
    ) -> Self {
        Self::new(
            document,
            UiSurfaceMode::WorldSpace3d {
                transform,
                size_meters,
                resolution,
                double_sided: false,
                depth_test: true,
            },
        )
    }
    pub fn id(&self) -> UiId {
        self.id
    }
    pub fn with_binding(mut self, binding: UiBinding) -> Self {
        self.bindings.push(binding);
        self
    }
    pub fn with_data_source(mut self, source: UiDataSource) -> Self {
        self.source = source;
        self
    }
    pub fn with_live_preview(mut self) -> Self {
        self.preview = UiLivePreviewMode::Live;
        self
    }
    /// Screen paint and hit-test order, independent of world render layers.
    pub fn with_layer(mut self, layer: i32) -> Self {
        self.layer = layer;
        self
    }
    pub fn mount(self, app: &mut App) -> Result<UiId, PluginError> {
        if app.world().get_non_send::<Ui>().is_none() {
            return Err(PluginError::SetupFailed {
                plugin: crate::UI_PLUGIN_ID,
                message: "Install UiPlugin before mounting UI".into(),
            });
        }
        crate::binding::validate_mount(
            app,
            self.id,
            self.mode,
            &self.source,
            self.bindings
                .iter()
                .map(|b| (b.prefix.as_str(), b.fields.map(|fields| fields()))),
        )?;
        for binding in self.bindings {
            (binding.install)(app, self.id, &binding.prefix, self.preview)?;
        }
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        ui.mount_at(self.id, self.document, self.mode, None);
        ui.set_overlay_z_order(self.id, self.layer);
        ui.set_data_source(self.id, self.source);
        Ok(self.id)
    }
}
