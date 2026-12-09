use nara_asset::Handle;
pub use nara_core::{Extent2d, ViewportRect};
use nara_window::{PresentMode, WindowId, WindowResolution};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RenderImage2d {
    pub width: u32,
    pub height: u32,
}

impl RenderImage2d {
    /// Allocates the logical identity of one image target. Retain it across frame and extent changes.
    pub fn allocate_handle() -> Result<Handle<Self>, nara_asset::AssetError> {
        nara_asset::allocate_anonymous_handle()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderTarget {
    #[default]
    PrimaryWindow,
    Window(WindowId),
    Image(Handle<RenderImage2d>),
}

impl RenderTarget {
    #[cfg(feature = "runtime")]
    pub(crate) fn canonical(self, primary: Option<WindowId>) -> Self {
        if self == Self::PrimaryWindow {
            Self::Window(primary.unwrap_or(WindowId::PRIMARY))
        } else {
            self
        }
    }

    #[must_use]
    pub fn window_id(self, primary_window_id: Option<WindowId>) -> Option<WindowId> {
        match self {
            Self::PrimaryWindow => Some(primary_window_id.unwrap_or(WindowId::PRIMARY)),
            Self::Window(window_id) => Some(window_id),
            Self::Image(_) => None,
        }
    }
}

/// Immutable window state admitted for one render-frame submission.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderWindowPacket {
    pub id: WindowId,
    pub resolution: WindowResolution,
    pub present_mode: PresentMode,
}

/// Immutable image target admitted for one render-frame submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderImagePacket {
    pub(crate) image: Handle<RenderImage2d>,
    pub(crate) extent: Extent2d,
    post_process: PostProcessMode,
}

/// Whether an image target participates in the scene's post-processing chain.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PostProcessMode {
    #[default]
    Inherit,
    /// Preserve auxiliary data such as a selection mask. View and overlay passes still run.
    Disabled,
}

impl RenderImagePacket {
    pub fn new(
        image: Handle<RenderImage2d>,
        extent: Extent2d,
    ) -> Result<Self, crate::RenderFramePacketError> {
        if extent.is_empty() {
            return Err(crate::RenderFramePacketError::ImageTargetHasZeroExtent);
        }
        Ok(Self {
            image,
            extent,
            post_process: PostProcessMode::Inherit,
        })
    }

    #[must_use]
    pub const fn with_post_process_mode(mut self, mode: PostProcessMode) -> Self {
        self.post_process = mode;
        self
    }

    #[must_use]
    pub const fn post_process_mode(self) -> PostProcessMode {
        self.post_process
    }

    #[must_use]
    pub const fn image(self) -> Handle<RenderImage2d> {
        self.image
    }

    #[must_use]
    pub const fn extent(self) -> Extent2d {
        self.extent
    }
}

/// The one physical target owned by a render frame transaction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RenderFrameTarget {
    Window(RenderWindowPacket),
    Image(RenderImagePacket),
}

impl RenderFrameTarget {
    #[must_use]
    pub const fn logical_id(self) -> RenderTarget {
        match self {
            Self::Window(window) => RenderTarget::Window(window.id),
            Self::Image(image) => RenderTarget::Image(image.image()),
        }
    }

    #[must_use]
    pub const fn extent(self) -> Extent2d {
        match self {
            Self::Window(window) => Extent2d {
                width: window.resolution.physical_width,
                height: window.resolution.physical_height,
            },
            Self::Image(image) => image.extent,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/target.rs"]
mod tests;
