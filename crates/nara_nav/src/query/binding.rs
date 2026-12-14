use std::sync::Arc;

use nara_asset::{AssetProductRef, AssetServer, AssetSlotRevision, Assets};
use nara_ecs::{DetectChangesMut, Res, ResMut};

use crate::{NavMesh3dAsset, NavMesh3dQuery, NavMeshError};

use crate::asset::AssetBinding;

impl NavMesh3dQuery {
    /// Installs a resident navigation product, or refreshes it if the slot revision changed.
    /// `Ok(true)` publishes a complete new surface. `Ok(false)` keeps the current surface and
    /// handles. On error the current query remains usable. A successful replacement keeps the
    /// query's filter and reapplies carves, and replaces triangle labels and links with those of
    /// the cooked mesh. Runtime triangle edits and added links are scoped to their old mesh.
    ///
    /// Load or request the product through `nara_asset` before binding. With
    /// [`crate::Nav3dPlugin`], a bound query observes subsequent publications automatically.
    pub fn refresh_from_assets(
        &mut self,
        product: AssetProductRef,
        server: &AssetServer,
        assets: &Assets<NavMesh3dAsset>,
    ) -> Result<bool, NavMeshError> {
        let handle = server
            .get_product_handle(product)
            .ok_or(NavMeshError::NotResident(product))?;
        let asset = assets
            .get(handle)
            .ok_or(NavMeshError::NotResident(product))?;
        let revision = assets.slot_revision(handle);
        if self
            .binding
            .as_ref()
            .is_some_and(|previous| previous.product == product && previous.revision == revision)
        {
            return Ok(false);
        }

        let mut candidate = Self::new(Arc::new(asset.clone()))?;
        candidate.filter = self.filter.clone();
        candidate.set_source_to_local(self.source_to_local);
        if let Some(surface) = &self.surface {
            candidate.set_carves(surface.carves.clone());
        }
        candidate.binding = Some(AssetBinding { product, revision });
        *self = candidate;
        Ok(true)
    }

    /// The source-scoped identity and last installed slot revision of a bound query.
    #[must_use]
    pub fn asset_binding(&self) -> Option<(AssetProductRef, &AssetSlotRevision)> {
        let binding = self.binding.as_ref()?;
        Some((binding.product, &binding.revision))
    }

    pub(super) fn refresh_bound(
        &mut self,
        server: &AssetServer,
        assets: &Assets<NavMesh3dAsset>,
    ) -> Result<bool, NavMeshError> {
        let Some((product, _)) = self.asset_binding() else {
            return Ok(false);
        };
        self.refresh_from_assets(product, server, assets)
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
        .is_ok_and(|changed| changed)
    {
        query.set_changed();
    }
}

#[cfg(test)]
mod tests;
