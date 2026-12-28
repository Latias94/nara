use nara_asset::{AssetProductRef, AssetServer, Assets, Handle};
use nara_ecs::{DetectChangesMut, Res, ResMut};

use crate::{NavBinding, NavBindingTarget, NavMesh3dAsset, NavMesh3dQuery, NavMeshError};

impl NavMesh3dQuery {
    /// Follow a slot, including one that has not loaded yet. Keep the installed surface
    /// until a complete replacement can be published.
    pub fn bind_handle(&mut self, handle: Handle<NavMesh3dAsset>) {
        NavBinding::bind(&mut self.binding, NavBindingTarget::Handle(handle));
    }

    /// Follow the source-scoped product even before the asset server allocates its handle.
    pub fn bind_product(&mut self, product: AssetProductRef) {
        NavBinding::bind(&mut self.binding, NavBindingTarget::Product(product));
    }

    #[must_use]
    pub fn asset_binding(&self) -> Option<&NavBinding<NavMesh3dAsset>> {
        self.binding.as_ref()
    }

    #[must_use]
    pub fn last_reload_error(&self) -> Option<&NavMeshError> {
        self.binding.as_ref()?.last_reload_error.as_ref()
    }

    /// Bind and poll immediately. Unavailable products remain pending and rejected revisions
    /// keep returning the cached error until a new publication arrives.
    pub fn refresh_from_assets(
        &mut self,
        product: AssetProductRef,
        server: &AssetServer,
        assets: &Assets<NavMesh3dAsset>,
    ) -> Result<bool, NavMeshError> {
        self.bind_product(product);
        let changed = self.refresh_bound(server, assets);
        if self.binding.as_ref().is_some_and(|b| b.pending) {
            return Err(NavMeshError::NotResident(product));
        }
        if let Some(error) = self.last_reload_error() {
            return Err(error.clone());
        }
        Ok(changed)
    }

    pub(super) fn refresh_bound(
        &mut self,
        server: &AssetServer,
        assets: &Assets<NavMesh3dAsset>,
    ) -> bool {
        let Some(mut binding) = self.binding.take() else {
            return false;
        };
        let (changed, candidate) = binding.poll(server, assets, |asset| {
            let mut candidate = Self::new(asset)?;
            candidate.runtime.record_mount(&self.runtime);
            candidate.filter = self.filter.clone();
            candidate.set_source_to_local(self.source_to_local);
            if let Some(surface) = &self.surface {
                candidate.restore_links(self)?;
                candidate.set_carves(surface.carves.clone());
            }
            Ok(candidate)
        });
        if let Some(candidate) = candidate {
            *self = candidate;
        }
        self.binding = Some(binding);
        changed
    }
}

pub(crate) fn refresh_bound_mesh(
    mut query: ResMut<NavMesh3dQuery>,
    server: Res<AssetServer>,
    assets: Res<Assets<NavMesh3dAsset>>,
    #[cfg(feature = "rollback")] pinned: Option<Res<crate::rollback::PinnedAssetBindings>>,
) {
    #[cfg(feature = "rollback")]
    if pinned.is_some() {
        return;
    }
    if query
        .bypass_change_detection()
        .refresh_bound(&server, &assets)
    {
        query.set_changed();
    }
}

#[cfg(test)]
mod tests;
