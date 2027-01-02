use std::sync::Arc;

use fret_base::{ControlEvent, ControlInput, ValuePort};
use fret_core::{
    ChangeSource, NodeId, SeatId, UiTree,
    layout::{Edges, Length, ViewportMetrics},
};
use fret_data::{BlueprintError, ColorScheme, PathPrivacy, SurfaceEnvironment, UiValue};

use super::{DocumentMount, UiDocument, mounting::bundle_error};
use crate::mounted_asset::UiResources;

#[cfg(test)]
thread_local! {
    pub(crate) static CANDIDATE_CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl UiDocument {
    pub(crate) fn detached(&self) -> Result<Self, BlueprintError> {
        self.detached_with(&self.inner.resources)
    }

    fn detached_with(&self, resources: &Arc<UiResources>) -> Result<Self, BlueprintError> {
        #[cfg(test)]
        CANDIDATE_CONSTRUCTIONS.set(CANDIDATE_CONSTRUCTIONS.get() + 1);
        let snapshot = self.inner.data.snapshot();
        let mut state = super::mounting::DocumentState::new();
        state.data.hydrate(&snapshot);
        let live_tree = &self.inner.tree;
        let (locale, direction) = if let Some(localizer) = self.inner.data.localizer() {
            (Some(localizer.locale()), localizer.direction())
        } else if let Some(profile) = &self.inner.language {
            (Some(profile.locale.as_str()), profile.layout_direction())
        } else {
            (live_tree.root_locale(), live_tree.root_direction())
        };
        state
            .tree
            .set_root_language(direction, locale.map(Into::into));
        state.data.set_system_locale(
            locale.or_else(|| direction.is_rtl().then_some("und")),
            direction,
        );
        state.tree.set_reduced_motion(live_tree.reduced_motion());
        let environment = self.live_environment();
        let template = &self.inner.template;
        // Public snapshots omit secrets. Keep bound private values private in staging.
        let mut copy_private = |name: &str| -> Result<(), BlueprintError> {
            let data = &self.inner.data;
            if let Some(path) = data.find_path(name)
                && data.privacy(path) == Some(PathPrivacy::Secret)
            {
                let copy = state.data.path(name);
                super::mounting::protect_path(&mut state.data, copy).map_err(bundle_error)?;
                if let Some(text) = data.secret_str(path) {
                    let _ = state.data.set_secret_str(copy, text);
                } else if let Some(value) = data.get(path).filter(|value| **value != UiValue::Null)
                {
                    let _ = state.data.set(copy, value.clone());
                }
            }
            Ok(())
        };
        let mut candidate = match self.inner.mount() {
            DocumentMount::Bundle { program, .. } => {
                for name in &program.bindings.externs {
                    copy_private(name)?;
                }
                Self::mount_bundle(
                    state,
                    program.clone(),
                    template,
                    Arc::clone(resources),
                    environment,
                )
                .map_err(bundle_error)?
            }
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            DocumentMount::Source(mount) => {
                let module = mount.module().expect("source module");
                for (name, _, _) in module.public_bundle_externs().unwrap_or_default() {
                    copy_private(name)?;
                }
                Self::mount_source(
                    state,
                    Arc::clone(module),
                    template,
                    Arc::clone(resources),
                    mount.namespace().cloned(),
                    environment,
                )?
            }
        };
        candidate.inner.data.hydrate(&snapshot);
        let root = candidate.root();
        let inner = &mut candidate.inner;
        let (tree, data, controls) = (&mut *inner.tree, &mut *inner.data, &mut *inner.controls);
        if let Some(environment) = environment {
            data.set_surface_environment(tree, root, environment);
        }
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
                    .find(|part| part.owner().part().0 == "input")
                    .map_or(copy, |part| part.node());
                if controls
                    .handle(
                        tree,
                        data,
                        root,
                        ControlInput::new(
                            target,
                            ChangeSource::Programmatic,
                            SeatId::PRIMARY,
                            ControlEvent::Commit(live.accepted_value().clone()),
                        ),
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
        let mount = inner.mount.as_mut().expect("live document mount");
        controls.flush(tree, data, mount.mounted_mut())?;
        super::mounting::settle_privacy(
            tree,
            data,
            mount.mounted_mut(),
            &mut inner.contract_revision,
        )?;
        candidate.inner.clock = self.inner.clock;
        candidate.inner.input_handler = self.inner.input_handler;
        #[cfg(feature = "wgpu")]
        {
            candidate.inner.consumed_extraction = self.inner.consumed_extraction;
            candidate.inner.atlas_regions = self.inner.atlas_regions.clone();
        }
        // Mounting already installed the resource fonts. Replay only explicit additions.
        for (id, index, blob) in &self.inner.registered_fonts {
            candidate.register_face(*id, *index, || blob.clone());
        }
        candidate.inner.language.clone_from(&self.inner.language);
        candidate.apply_language_fonts();
        Ok(candidate)
    }

    pub(super) fn live_environment(&self) -> Option<SurfaceEnvironment> {
        let surface = match self.inner.mount() {
            DocumentMount::Bundle { mount, .. } => self.inner.tree.interaction_root(mount.root()),
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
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
        let [metrics_w, metrics_h] = metrics.size();
        let safe_area = metrics.safe_area();
        let mut environment = SurfaceEnvironment::new(
            metrics
                .with_size([number("$env.vw", metrics_w), number("$env.vh", metrics_h)])
                .with_safe_area(Edges {
                    top: number("$env.safe-top", safe_area.top),
                    right: number("$env.safe-right", safe_area.right),
                    bottom: number("$env.safe-bottom", safe_area.bottom),
                    left: number("$env.safe-left", safe_area.left),
                }),
            number("$env.dpi", 1.0),
            number("$env.scale", 1.0),
        );
        if let Some(UiValue::Length(Length::Px(inset))) = token("$env.keyboard-inset-bottom") {
            environment.keyboard_inset_bottom = *inset;
        }
        environment.pointer_coarse = flag("$env.pointer-coarse");
        environment.color_scheme = match token("$env.color-scheme").and_then(UiValue::as_str) {
            Some("light") => Some(ColorScheme::Light),
            Some("dark") => Some(ColorScheme::Dark),
            _ => None,
        };
        environment.high_contrast = flag("$env.high-contrast");
        environment.reduced_transparency = flag("$env.reduced-transparency");
        environment.hud_scale = self
            .inner
            .data
            .surface_hud_scale(self.inner.tree.id(), surface);
        environment.font_scale = number("$env.font-scale", 1.0);
        environment.hdr_headroom = number("$env.hdr-headroom", 1.0);
        environment.sdr_white_scale = number("$env.sdr-white-scale", 1.0);
        // The store exposes the current breakpoint bucket, so reproduce it at the sampled width.
        if let Some(bucket) = token("$env.bp").and_then(UiValue::as_str)
            && let Some(index) = ["sm", "md", "lg", "xl"]
                .iter()
                .position(|&name| name == bucket)
        {
            let width = environment.viewport.size()[0];
            let bp = &mut environment.breakpoints;
            for (level, threshold) in [&mut bp.md, &mut bp.lg, &mut bp.xl].into_iter().enumerate() {
                *threshold = if level < index {
                    threshold.min(width)
                } else {
                    threshold.max(width.next_up())
                };
            }
        }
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
