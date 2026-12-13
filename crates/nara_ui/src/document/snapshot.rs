use std::sync::Arc;

use fret_base::{ControlEvent, ControlInput, ValuePort};
use fret_core::{ChangeSource, NodeId, SeatId, UiTree, layout::ViewportMetrics};
use fret_data::{BlueprintError, ColorScheme, SurfaceEnvironment, UiValue};

use super::{BundleProgram, DocumentMount, UiDocument, mounting::bundle_error};
use crate::mounted_asset::UiResources;

impl UiDocument {
    pub(crate) fn detached(&self) -> Result<Self, BlueprintError> {
        self.detached_with(None, &self.inner.resources)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn bundle_candidate(
        &self,
        program: BundleProgram,
        resources: &Arc<UiResources>,
    ) -> Result<Self, BlueprintError> {
        self.detached_with(Some(program), resources)
    }

    fn detached_with(
        &self,
        replacement: Option<BundleProgram>,
        resources: &Arc<UiResources>,
    ) -> Result<Self, BlueprintError> {
        let snapshot = self.inner.data.snapshot();
        let mut state = super::mounting::DocumentState::new();
        state.data.hydrate(&snapshot);
        let environment = self.live_environment();
        let template = &self.inner.template;
        let mut candidate = match (replacement.as_ref(), self.inner.mount()) {
            (Some(program), _) | (None, DocumentMount::Bundle { program, .. }) => {
                Self::mount_bundle(
                    state,
                    program.clone(),
                    template,
                    Arc::clone(resources),
                    environment,
                )
                .map_err(bundle_error)?
            }
            #[cfg(feature = "fret-source")]
            (None, DocumentMount::Source(mount)) => Self::mount_source(
                state,
                Arc::clone(mount.module()),
                template,
                Arc::clone(resources),
                Some(mount.namespace().clone()),
                environment,
            )?,
        };
        candidate.inner.data.hydrate(&snapshot);
        let root = candidate.root();
        let inner = &mut candidate.inner;
        let (tree, data, controls) = (&mut *inner.tree, &mut *inner.data, &mut *inner.controls);
        let mut nodes = vec![(self.root(), root)];
        while let Some((live, copy)) = nodes.pop() {
            nodes.extend(match_children(&self.inner.tree, live, tree, copy));
            let Some(live) = self
                .inner
                .controls
                .control(live)
                .and_then(|id| self.inner.controls.state(id))
            else {
                continue;
            };
            let Some(detached) = controls.control(copy).and_then(|id| controls.state(id)) else {
                continue;
            };
            if matches!(live.port(), ValuePort::Local(_))
                && matches!(detached.port(), ValuePort::Local(_))
                && live.accepted_value() != detached.accepted_value()
            {
                let target = detached
                    .parts()
                    .iter()
                    .find(|part| part.owner.part.0 == "input")
                    .map_or(copy, |part| part.node);
                if controls
                    .handle(
                        tree,
                        data,
                        root,
                        ControlInput {
                            target,
                            source: ChangeSource::Programmatic,
                            seat: SeatId::PRIMARY,
                            event: ControlEvent::Commit(live.accepted_value().clone()),
                        },
                    )
                    .is_none()
                {
                    return Err(BlueprintError::new(
                        Default::default(),
                        "cannot replay retained local control value",
                    ));
                }
            }
        }
        match inner.mount.as_mut().expect("live document mount") {
            DocumentMount::Bundle { mount, .. } => controls
                .flush_bundle(tree, data, mount)
                .map_err(bundle_error)?,
            #[cfg(feature = "fret-source")]
            DocumentMount::Source(mount) => controls.flush(tree, data, mount)?,
        }
        candidate.inner.clock = self.inner.clock;
        candidate.inner.registered_fonts = self.inner.registered_fonts.clone();
        candidate.inner.input_handler = self.inner.input_handler;
        #[cfg(feature = "wgpu")]
        {
            candidate.inner.consumed_extraction = self.inner.consumed_extraction;
            candidate.inner.atlas_regions = self.inner.atlas_regions.clone();
        }
        candidate.install_fonts(resources);
        Ok(candidate)
    }

    pub(super) fn live_environment(&self) -> Option<SurfaceEnvironment> {
        let surface = match self.inner.mount() {
            DocumentMount::Bundle { mount, .. } => self.inner.tree.interaction_root(mount.root()),
            #[cfg(feature = "fret-source")]
            DocumentMount::Source(mount) => mount.presenting_surface(),
        };
        let token = |name| {
            self.inner
                .data
                .surface_environment_path(self.inner.tree.id(), surface, name)
                .and_then(|path| self.inner.data.public_value(path))
        };
        let number = |name, default| {
            token(name)
                .and_then(UiValue::as_f64)
                .map_or(default, |value| value as f32)
        };
        let flag = |name| token(name).and_then(UiValue::as_bool).unwrap_or_default();
        let metrics = self
            .inner
            .prepared
            .map(|input| input.viewport)
            .or_else(|| {
                token("$env.vw")?.as_f64()?;
                Some(ViewportMetrics::new([0.0; 2]))
            })?;
        let mut environment =
            SurfaceEnvironment::new(metrics, number("$env.dpi", 1.0), number("$env.scale", 1.0));
        environment.viewport.size = [
            number("$env.vw", metrics.size[0]),
            number("$env.vh", metrics.size[1]),
        ];
        environment.viewport.safe_area.top = number("$env.safe-top", metrics.safe_area.top);
        environment.viewport.safe_area.right = number("$env.safe-right", metrics.safe_area.right);
        environment.viewport.safe_area.bottom =
            number("$env.safe-bottom", metrics.safe_area.bottom);
        environment.viewport.safe_area.left = number("$env.safe-left", metrics.safe_area.left);
        environment.color_scheme = match token("$env.color-scheme").and_then(UiValue::as_str) {
            Some("light") => Some(ColorScheme::Light),
            Some("dark") => Some(ColorScheme::Dark),
            _ => None,
        };
        environment.high_contrast = flag("$env.high-contrast");
        environment.reduced_transparency = flag("$env.reduced-transparency");
        environment.font_scale = number("$env.font-scale", 1.0);
        environment.hdr_headroom = number("$env.hdr-headroom", 1.0);
        Some(environment)
    }
}

fn match_children(
    live: &UiTree,
    live_parent: NodeId,
    copy: &UiTree,
    copy_parent: NodeId,
) -> Vec<(NodeId, NodeId)> {
    let live_children = live.children(live_parent);
    copy.children(copy_parent)
        .iter()
        .enumerate()
        .filter_map(|(index, &node)| {
            let peer = if let Some(key) = copy.key(node) {
                live_children
                    .iter()
                    .copied()
                    .find(|&child| live.key(child) == Some(key))?
            } else {
                *live_children.get(index)?
            };
            Some((peer, node))
        })
        .collect()
}
