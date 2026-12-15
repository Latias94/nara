use super::NavMeshError;
use nara_asset::{AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle};
use std::sync::Arc;

/// The product is resolved anew on each publication, a handle follows one typed slot.
#[derive(Debug, Clone, PartialEq)]
pub enum NavBindingTarget<T> {
    Product(AssetProductRef),
    Handle(Handle<T>),
}

/// Loading and validation diagnostics scoped to the current binding target.
/// Rejected revisions leave the last accepted query installed. A missing slot is pending.
#[derive(Debug, Clone, PartialEq)]
pub struct NavBinding<T> {
    pub target: NavBindingTarget<T>,
    pub last_accepted_revision: Option<AssetSlotRevision>,
    pub last_rejected_revision: Option<AssetSlotRevision>,
    pub pending: bool,
    pub last_reload_error: Option<NavMeshError>,
}

impl<T: PartialEq + Clone + nara_asset::Asset> NavBinding<T> {
    pub(crate) fn bind(slot: &mut Option<Self>, target: NavBindingTarget<T>) {
        if slot.as_ref().is_none_or(|current| current.target != target) {
            *slot = Some(Self {
                target,
                last_accepted_revision: None,
                last_rejected_revision: None,
                pending: true,
                last_reload_error: None,
            });
        }
    }

    /// Only a new resident revision reaches the candidate builder. Return the transition
    /// separately so change detection includes a first rejection or loss of residency.
    pub(crate) fn poll<Q>(
        &mut self,
        server: &AssetServer,
        assets: &Assets<T>,
        build: impl FnOnce(Arc<T>) -> Result<Q, NavMeshError>,
    ) -> (bool, Option<Q>) {
        let handle = match self.target {
            NavBindingTarget::Product(product) => server.get_product_handle(product),
            NavBindingTarget::Handle(handle) => Some(handle),
        };
        let Some((handle, asset)) = handle.and_then(|handle| Some((handle, assets.get(handle)?)))
        else {
            return (!std::mem::replace(&mut self.pending, true), None);
        };
        let revision = assets.slot_revision(handle);
        let was_pending = std::mem::replace(&mut self.pending, false);
        if self.last_accepted_revision.as_ref() == Some(&revision)
            || self.last_rejected_revision.as_ref() == Some(&revision)
        {
            return (was_pending, None);
        }
        match build(Arc::new(asset.clone())) {
            Ok(candidate) => {
                self.last_accepted_revision = Some(revision);
                self.last_reload_error = None;
                (true, Some(candidate))
            }
            Err(error) => {
                self.last_rejected_revision = Some(revision);
                self.last_reload_error = Some(error);
                (true, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use nara_app::App;
    use nara_asset::{AssetPlugin, allocate_anonymous_handle};
    use std::time::Duration;

    macro_rules! binding_test {
        ($test:ident, $plugin:ident, $query:ident, $mesh:ident, $points:expr) => {
            #[test]
            fn $test() {
                let mut app = App::new();
                app.add_plugins((AssetPlugin, $plugin)).unwrap();
                let product = AssetProductRef::primary(
                    "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
                );
                let handle = allocate_anonymous_handle::<$mesh>().unwrap();
                app.world_mut()
                    .unwrap()
                    .resource_mut::<$query>()
                    .bind_product(product);
                app.update_with_delta(Duration::ZERO).unwrap();
                let binding = app.world().resource::<$query>().asset_binding().unwrap();
                assert!(binding.pending);
                assert_eq!(binding.target, NavBindingTarget::Product(product));
                app.world_mut()
                    .unwrap()
                    .resource_mut::<$query>()
                    .bind_handle(handle);
                app.update_with_delta(Duration::ZERO).unwrap();
                let binding = app.world().resource::<$query>().asset_binding().unwrap();
                assert!(binding.pending && binding.last_accepted_revision.is_none());
                assert_eq!(binding.target, NavBindingTarget::Handle(handle));
                let publish = |app: &mut App, mesh: $mesh| {
                    app.world_mut()
                        .unwrap()
                        .resource_mut::<Assets<$mesh>>()
                        .insert(handle, mesh);
                    app.update_with_delta(Duration::ZERO).unwrap();
                    app.world()
                        .resource::<Assets<$mesh>>()
                        .slot_revision(handle)
                };
                let good = $mesh::new($points, vec![[0, 1, 2]]).unwrap();
                let accepted = publish(&mut app, good.clone());
                // Exercise a malformed typed publication past the cooked decoder.
                let mut bad = good.clone();
                bad.triangle_areas = Arc::default();
                let rejected = publish(&mut app, bad);
                let query = app.world().resource::<$query>();
                assert_eq!(query.mesh(), Some(&good));
                assert_eq!(
                    query.last_reload_error(),
                    Some(&NavMeshError::InvalidAreaCount)
                );
                let mut binding = query.asset_binding().unwrap().clone();
                assert!(!binding.pending);
                assert_eq!(binding.last_accepted_revision, Some(accepted));
                assert_eq!(binding.last_rejected_revision, Some(rejected));
                let (changed, _) = binding.poll::<()>(
                    app.world().resource::<AssetServer>(),
                    app.world().resource::<Assets<$mesh>>(),
                    |_| panic!("retried rejected revision"),
                );
                assert!(!changed);
                let recovered = publish(&mut app, good.clone());
                let query = app.world().resource::<$query>();
                assert_eq!(query.mesh(), Some(&good));
                assert!(query.last_reload_error().is_none());
                assert_eq!(
                    query.asset_binding().unwrap().last_accepted_revision,
                    Some(recovered)
                );
            }
        };
    }
    #[cfg(feature = "2d")]
    binding_test!(
        reload_2d,
        Nav2dPlugin,
        NavMesh2dQuery,
        NavMesh2dAsset,
        vec![glam::Vec2::ZERO, glam::Vec2::X, glam::Vec2::Y]
    );
    #[cfg(feature = "3d")]
    binding_test!(
        reload_3d,
        Nav3dPlugin,
        NavMesh3dQuery,
        NavMesh3dAsset,
        vec![glam::Vec3::ZERO, glam::Vec3::X, glam::Vec3::Z]
    );
}
