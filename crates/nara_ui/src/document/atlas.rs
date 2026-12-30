use std::collections::HashMap;

use fret_core::{
    AtlasRegion, DirtyFlags, NodeId, NodeKind, TextureResolution, TextureResource, UiTree,
};
use fret_render::{TextureId, UvRect};

use super::UiDocument;

#[cfg(feature = "wgpu")]
pub(crate) type AtlasRegions = HashMap<TextureId, (TextureId, AtlasRegion)>;

#[cfg(feature = "wgpu")]
#[derive(Debug)]
pub(super) struct SpriteAtlasBinding {
    texture: TextureId,
    logical: TextureResource,
    mapped: TextureResource,
}

impl UiDocument {
    #[cfg(feature = "wgpu")]
    pub(crate) fn set_atlas_regions(&mut self, regions: AtlasRegions) {
        if regions != self.inner.atlas_regions {
            restore_sprite_resources(&mut self.inner.tree, &mut self.inner.sprite_resources);
            self.inner.atlas_regions = regions;
            self.inner.tree.mark_dirty(self.root(), DirtyFlags::PAINT);
        }
    }

    #[cfg(feature = "wgpu")]
    pub(super) fn restore_atlas_bindings_for_flush(&mut self, refresh: bool) {
        if !self.inner.sprite_resources.is_empty()
            && (refresh || self.inner.data.has_pending_publication(&self.inner.tree))
        {
            restore_sprite_resources(&mut self.inner.tree, &mut self.inner.sprite_resources);
        }
    }
}

#[cfg(feature = "wgpu")]
#[derive(Debug, Default)]
pub(super) struct AtlasScratch {
    pending: Vec<NodeId>,
    mapped: std::collections::HashSet<NodeId>,
    pub(super) originals: Vec<(NodeId, NodeKind, TextureResource)>,
}

#[cfg(feature = "wgpu")]
pub(super) struct ViewportAtlasRestore<'a> {
    pub(super) tree: &'a mut UiTree,
    pub(super) scratch: &'a mut AtlasScratch,
}

#[cfg(feature = "wgpu")]
impl Drop for ViewportAtlasRestore<'_> {
    fn drop(&mut self) {
        self.scratch.mapped.clear();
        for (id, original, resource) in self.scratch.originals.drain(..) {
            if let Ok(mut node) = self.tree.node_mut(id) {
                let _ = node.set_kind(original);
                let _ = self.tree.set_texture_resource(id, resource);
            }
        }
    }
}

#[cfg(feature = "wgpu")]
fn restore_sprite_resources(
    tree: &mut UiTree,
    resources: &mut HashMap<NodeId, SpriteAtlasBinding>,
) {
    for (id, binding) in resources.drain() {
        if let Some(NodeKind::Sprite { texture, .. }) = tree.kind(id)
            && *texture == binding.texture
            && let Some(mut resource) = tree.texture_resource(id).copied()
            && resource.resolution == binding.mapped.resolution
        {
            resource.resolution = binding.logical.resolution;
            let _ = tree.set_texture_resource(id, resource);
        }
    }
}

#[cfg(feature = "wgpu")]
pub(super) fn map_atlas_nodes(
    tree: &mut UiTree,
    root: NodeId,
    regions: &AtlasRegions,
    sprite_resources: &mut HashMap<NodeId, SpriteAtlasBinding>,
    scratch: &mut AtlasScratch,
) {
    let AtlasScratch {
        pending,
        mapped: visited,
        originals,
    } = scratch;
    pending.clear();
    pending.push(root);
    while let Some(id) = pending.pop() {
        pending.extend_from_slice(tree.children(id));
        let resource = tree.texture_resource(id).copied().unwrap_or_default();
        match tree.kind(id) {
            Some(NodeKind::Sprite { texture, .. }) => {
                // The authored binding remains the logical sprite ID. Keep its resource
                // resolution for the next binding settlement.
                let texture = *texture;
                let mut logical = resource;
                if let Some(binding) = sprite_resources.get(&id)
                    && binding.texture == texture
                    && binding.mapped.resolution == resource.resolution
                {
                    logical.resolution = binding.logical.resolution;
                }
                if let Some((page, region)) = logical
                    .effective_texture(Some(texture))
                    .and_then(|texture| regions.get(&texture))
                    .copied()
                {
                    let mapped = TextureResource {
                        resolution: Some(TextureResolution::Ready(page)),
                        ..logical
                    };
                    if tree.set_texture_resource(id, mapped).is_ok()
                        && tree.set_atlas_region(id, Some(region)).is_ok()
                    {
                        sprite_resources.insert(
                            id,
                            SpriteAtlasBinding {
                                texture,
                                logical,
                                mapped,
                            },
                        );
                    }
                } else {
                    let _ = tree.set_atlas_region(id, None);
                    let _ = tree.set_texture_resource(id, logical);
                    sprite_resources.remove(&id);
                }
            }
            Some(
                original @ NodeKind::Viewport {
                    texture,
                    uv,
                    fit,
                    interactive,
                },
            ) => {
                if visited.contains(&id) {
                    continue;
                }
                let Some((page, region)) = resource
                    .effective_texture(*texture)
                    .and_then(|texture| regions.get(&texture))
                    .copied()
                else {
                    continue;
                };
                let original = original.clone();
                let width = region.uv.u1 - region.uv.u0;
                let height = region.uv.v1 - region.uv.v0;
                let uv = UvRect {
                    u0: region.uv.u0 + uv.u0 * width,
                    v0: region.uv.v0 + uv.v0 * height,
                    u1: region.uv.u0 + uv.u1 * width,
                    v1: region.uv.v0 + uv.v1 * height,
                };
                let mapped = NodeKind::Viewport {
                    texture: Some(page),
                    uv,
                    fit: *fit,
                    interactive: *interactive,
                };
                if let Ok(mut node) = tree.node_mut(id) {
                    visited.insert(id);
                    originals.push((id, original, resource));
                    let _ = node.set_kind(mapped);
                    let _ = tree.set_texture_resource(
                        id,
                        TextureResource {
                            resolution: Some(TextureResolution::Ready(page)),
                            ..resource
                        },
                    );
                }
            }
            _ => {}
        }
    }
}
