use std::{collections::HashMap, sync::Arc};

use fret_core::{NodeId, TextureResolution, TextureResource, UiTree};
use fret_host::SharedGpuContext;
use fret_render::{AlphaMode, ColorTransfer, TextureId};
use fret_wgpu::{ExternalTextureDesc, TextureSamplerDesc};
use nara_asset::image::{ImageAsset, ImageColorSpace};
use nara_editor_core::{AssetThumbnail, AssetThumbnailCache};

use super::{AssetsPanel, Workspace};

#[derive(Default)]
pub(super) struct Thumbnails {
    cache: AssetThumbnailCache,
    tiles: Vec<(String, Arc<AssetThumbnail>)>,
    uploaded: Vec<Arc<AssetThumbnail>>,
    ready: HashMap<String, (TextureId, [f32; 2])>,
    changed: bool,
}

impl Thumbnails {
    pub(super) fn begin(&mut self) {
        self.tiles.clear();
        self.changed = true;
    }

    pub(super) fn preview(&mut self, ws: &Workspace, path: &str) -> String {
        if self.tiles.len() >= 128
            || !crate::viewport::assets::supports_image(path)
            || ws.project.manifest().paths.assets != "assets"
        {
            return String::new();
        }
        let decode = |bytes: &[u8]| {
            ImageAsset::from_png(bytes, ImageColorSpace::Srgb).map_err(std::io::Error::other)
        };
        let Ok(image) = self
            .cache
            .get_or_decode(ws.project.directory(), path, decode)
        else {
            return String::new();
        };
        let label = format!("{}×{}", image.source.width, image.source.height);
        self.tiles.push((path.into(), image));
        label
    }
}

// Slot one belongs to the scene viewport. Keep this range stable across project switches.
fn texture_id(index: usize) -> TextureId {
    TextureId(0x4e41_0000 + index as u32)
}

impl AssetsPanel {
    pub fn reset_project(&mut self) {
        let uploaded = std::mem::take(&mut self.thumbnails.uploaded);
        *self = Self::default();
        self.thumbnails.uploaded = uploaded;
    }

    pub fn reset_textures(&mut self) {
        self.thumbnails.uploaded.clear();
        self.thumbnails.ready.clear();
        self.thumbnails.changed = true;
    }

    pub fn upload_thumbnails(&mut self, gpu: &mut SharedGpuContext) {
        let state = &mut self.thumbnails;
        if !std::mem::take(&mut state.changed) {
            return;
        }
        state.ready.clear();
        for index in state.tiles.len()..state.uploaded.len() {
            let _ = gpu.renderer.unregister_external_texture(texture_id(index));
        }
        state.uploaded.truncate(state.tiles.len());
        for (index, (path, image)) in state.tiles.iter().enumerate() {
            let id = texture_id(index);
            if !state
                .uploaded
                .get(index)
                .is_some_and(|old| Arc::ptr_eq(old, image))
            {
                let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Asset thumbnail"),
                    size: wgpu::Extent3d {
                        width: image.extent.width,
                        height: image.extent.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8UnormSrgb,
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                gpu.queue.write_texture(
                    texture.as_image_copy(),
                    &image.rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(image.extent.width * 4),
                        rows_per_image: None,
                    },
                    texture.size(),
                );
                let desc = ExternalTextureDesc::from_texture(
                    texture,
                    ColorTransfer::Linear,
                    AlphaMode::Straight,
                    TextureSamplerDesc::LINEAR,
                );
                if gpu.renderer.register_external_texture(id, desc).is_err() {
                    state.changed = true;
                    break;
                }
                if index == state.uploaded.len() {
                    state.uploaded.push(Arc::clone(image));
                } else {
                    state.uploaded[index] = Arc::clone(image);
                }
            }
            let size = [image.extent.width as f32, image.extent.height as f32];
            state.ready.insert(path.clone(), (id, size));
        }
    }

    pub fn bind_thumbnails(&self, tree: &mut UiTree, root: NodeId) {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            if tree.key(node) != Some("asset-thumbnail") {
                pending.extend_from_slice(tree.children(node));
                continue;
            }
            let preview = tree
                .authored_semantics(node)
                .and_then(|s| s.label.as_deref())
                .and_then(|path| self.thumbnails.ready.get(path))
                .copied();
            let _ = tree.set_texture_resource(
                node,
                TextureResource {
                    resolution: preview.map(|(id, _)| TextureResolution::Ready(id)),
                    ..Default::default()
                },
            );
            if let Ok(mut viewport) = tree.node_mut(node) {
                let _ = viewport.set_viewport_content_size(preview.map(|(_, size)| size));
            }
        }
    }
}
