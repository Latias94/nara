use super::*;

impl Ui {
    /// Returns the rendered panel geometry for the exact target, view, and presentation.
    /// A window target uses its resolved `WindowId`. An RTT target uses its rendered image handle.
    #[must_use]
    pub fn world_presentation(
        &self,
        id: UiId,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<WorldUiPresentation> {
        self.surfaces
            .borrow()
            .get(&id)?
            .world_presentation(target, view, stamp)
            .copied()
    }

    /// Discards hit geometry when a host that owns its RTT targets retires an image.
    pub fn retire_world_image(&mut self, image: Handle<RenderImage2d>) {
        for surface in self.surfaces.borrow_mut().values_mut() {
            #[cfg(feature = "ui-inspect")]
            surface.retire_inspection(RenderTarget::Image(image), None);
            surface.world_images.remove(&image);
        }
    }

    #[cfg(any(feature = "world-ui", all(test, feature = "ui-inspect")))]
    pub(crate) fn retire_expired_world_images(&mut self) {
        for surface in self.surfaces.borrow_mut().values_mut() {
            #[cfg(feature = "ui-inspect")]
            if surface
                .inspected_frame
                .as_ref()
                .and_then(|frame| frame.registration.as_ref())
                .is_some_and(|reg| !reg.is_live())
            {
                surface.inspected_frame = None;
            }
            surface.world_images.retain(|_, target| target.is_live());
        }
    }
}

/// A world panel's quad and projection for a successfully presented view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldUiPresentation {
    /// The projection and viewport used to render the panel.
    pub view: ExtractedView,
    /// The panel mode used by both painting and world-ray intersection.
    pub mode: UiSurfaceMode,
    /// GPU work attributed to this view's draw of the panel.
    pub work: UiFrameWork,
    pub(crate) layout_revision: u64,
    /// Frozen sort key used by the painter for panels without depth testing.
    pub(crate) painter_depth: f64,
}

pub(crate) struct WorldTargetPresentation {
    pub(crate) stamp: RenderPresentationStamp,
    pub(crate) views: Vec<WorldUiPresentation>,
    registration: Option<RenderImageRegistration>,
}

impl WorldTargetPresentation {
    pub(super) fn is_live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
    }
}

impl Surface {
    pub(crate) fn invalidate_world_input(&mut self) {
        #[cfg(feature = "ui-inspect")]
        {
            self.inspected_frame = None;
        }
        self.world_input_revision = self.world_input_revision.wrapping_add(1);
        self.world_focus = None;
        self.world_images.clear();
        if !self.world_presented.is_empty() {
            self.world_presented.clear();
            self.document.blur_world_input();
        }
    }

    pub(crate) fn retire_world_window(&mut self, window: WindowId) {
        #[cfg(feature = "ui-inspect")]
        self.retire_inspection(RenderTarget::Window(window), None);
        if self.world_presented.remove(&window).is_some()
            && (self.world_presented.is_empty()
                || self.world_focus.is_some_and(|(owner, _)| owner == window))
        {
            self.world_focus = None;
            self.document.blur_world_input();
        }
    }

    pub(crate) fn clear_world_target_views(&mut self, target: RenderTarget) {
        let entry = match target {
            RenderTarget::Window(window) => self.world_presented.get_mut(&window),
            RenderTarget::Image(image) => self.world_images.get_mut(&image),
            RenderTarget::PrimaryWindow => None,
        };
        if let Some(entry) = entry {
            entry.views.clear();
        }
    }

    pub(crate) fn publish_world_view(
        &mut self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: WorldUiPresentation,
        registration: Option<&RenderImageRegistration>,
    ) {
        let empty = || WorldTargetPresentation {
            stamp,
            views: Vec::new(),
            registration: registration.cloned(),
        };
        let current = match target {
            RenderTarget::Window(window) => {
                self.world_presented.entry(window).or_insert_with(empty)
            }
            RenderTarget::Image(image) => {
                self.world_images.retain(|_, target| target.is_live());
                self.world_images.entry(image).or_insert_with(empty)
            }
            RenderTarget::PrimaryWindow => return,
        };
        if current.stamp != stamp {
            current.views.clear();
            current.stamp = stamp;
            current.registration = registration.cloned();
        }
        current.views.push(view);
    }

    pub(crate) fn retire_empty_world_target(&mut self, target: RenderTarget) {
        match target {
            RenderTarget::Window(window) => {
                if self
                    .world_presented
                    .get(&window)
                    .is_some_and(|current| current.views.is_empty())
                {
                    self.retire_world_window(window);
                } else if let Some((owner, view)) = self.world_focus
                    && owner == window
                    && self.world_presented.get(&window).is_some_and(|current| {
                        !current.views.iter().any(|item| item.view.id == view)
                    })
                {
                    self.world_focus = None;
                    self.document.blur_world_input();
                }
            }
            RenderTarget::Image(image) => {
                if self
                    .world_images
                    .get(&image)
                    .is_some_and(|current| current.views.is_empty())
                {
                    self.world_images.remove(&image);
                }
            }
            RenderTarget::PrimaryWindow => {}
        }
    }

    pub(crate) fn routes_world_window(&self, window: WindowId) -> bool {
        self.world_presented.contains_key(&window)
            && self.world_focus.is_none_or(|(owner, _)| owner == window)
    }

    pub(crate) fn world_focus_presentation(
        &self,
        window: WindowId,
        stamp: RenderPresentationStamp,
    ) -> Option<&WorldUiPresentation> {
        let presented = self.world_presented.get(&window)?;
        if presented.stamp != stamp || !self.routes_world_window(window) {
            return None;
        }
        let mut views = presented
            .views
            .iter()
            .filter(|view| view.layout_revision == self.document.settled_layout_revision());
        self.world_focus
            .and_then(|(_, id)| views.clone().find(|view| view.view.id == id))
            .or_else(|| views.next())
    }

    pub(crate) fn world_presentation(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<&WorldUiPresentation> {
        let presented = match target {
            RenderTarget::Window(window) => self.world_presented.get(&window),
            RenderTarget::Image(image) => self.world_images.get(&image),
            RenderTarget::PrimaryWindow => None,
        }?;
        if presented.stamp != stamp || !presented.is_live() {
            return None;
        }
        presented.views.iter().find(|candidate| {
            candidate.view.id == view
                && candidate.layout_revision == self.document.settled_layout_revision()
        })
    }
}
