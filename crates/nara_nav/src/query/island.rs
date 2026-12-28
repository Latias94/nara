//! Rigid platforms and host admission for a moving crossing.
use super::*;
use crate::OffMeshLinkController3d;
use hodox::{LinkAnchor3d, OffMeshLinkDesc};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GangplankSettings {
    /// Maximum endpoint separation at which boarding can resume.
    pub engage: f64,
    /// Stop new boarders at this separation.
    pub release: f64,
    pub min_dwell_ticks: u64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Gangplank {
    pub settings: GangplankSettings,
    pub gate: OffMeshLinkController3d,
    pub since: u64,
}
impl NavMesh3dQuery {
    /// Pin the endpoints to their respective decks. The static island has ID zero.
    pub fn add_gangplank(
        &mut self,
        link: OffMeshLinkDesc<LinkAnchor3d>,
        settings: GangplankSettings,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let island = |anchor| match anchor {
            LinkAnchor3d::World(_) => None,
            LinkAnchor3d::IslandLocal { island, .. } => Some(island),
        };
        if island(link.start) == island(link.end)
            || !(0. <= settings.engage
                && settings.engage < settings.release
                && settings.release.is_finite())
            || settings.min_dwell_ticks == 0
        {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let surface = self.surface.as_mut().ok_or(NavQueryError::NoMesh)?;
        let id = OffMeshLinkId::allocate()?;
        self.runtime.insert(id, |tx, key| {
            tx.upsert_anchored_link(key, link, hodox::filter::OffMeshLinkPolicy::Closed)
        })?;
        let mut gate = OffMeshLinkController3d::new(id);
        gate.set_deck_policy(OffMeshLinkPolicy::Closed);
        surface.links.policies.insert(id, OffMeshLinkPolicy::Closed);
        self.gangplanks.insert(
            id,
            Gangplank {
                settings,
                gate,
                since: self.runtime.history.tick,
            },
        );
        self.motions.insert(id, Default::default());
        self.refresh_decks();
        Ok(id)
    }
    pub(super) fn refresh_decks(&mut self) {
        let view = self.view();
        self.gangplanks.retain(|id, _| {
            // A suspended crossing still has a policy even without resolved endpoints.
            if view.policy(self.runtime.ids[id]).is_none() {
                self.runtime.ids.remove(id);
                self.motions.remove(id);
                if let Some(surface) = &mut self.surface {
                    surface.links.policies.remove(id);
                }
                return false;
            }
            let motion = self
                .motions
                .get_mut(id)
                .expect("registered moving crossing");
            let resolved = view.link(self.runtime.ids[id]);
            motion.ready = resolved.is_some();
            if let Some(link) = resolved {
                motion.last = Some(link.points.map(from_h));
            }
            true
        });
        self.revision = Arc::new(());
    }
    /// Evaluate once before admitting new departures, using only committed passengers.
    pub fn update_gangplanks(
        &mut self,
        tick: u64,
        passengers: impl IntoIterator<Item = crate::ActiveOffMeshLink3d>,
    ) {
        self.begin_tick(tick);
        if self.gangplanks.is_empty() {
            return;
        }
        let tick = self.runtime.history.tick;
        let occupied: std::collections::BTreeSet<_> = passengers
            .into_iter()
            .filter(|p| p.progress > 0. && p.progress < 1.)
            .map(|p| p.id)
            .collect();
        let ids = self.gangplanks.keys().copied().collect::<Vec<_>>();
        for id in ids {
            let plank = self.gangplanks[&id];
            if tick.saturating_sub(plank.since) < plank.settings.min_dwell_ticks {
                continue;
            }
            let distance = self
                .view()
                .link(self.runtime.ids[&id])
                .map_or(f64::INFINITY, hodox::ResolvedLink::distance);
            use OffMeshLinkPolicy::*;
            let next = match plank.gate.policy() {
                Open if distance >= plank.settings.release => DrainOnly,
                DrainOnly if !occupied.contains(&id) => Closed,
                Closed if distance <= plank.settings.engage => Open,
                _ => continue,
            };
            self.set_off_mesh_link_policy(id, next);
        }
    }
    pub(super) fn deck_crossing(
        &self,
        saved: &crate::ActiveOffMeshLink3d,
        bound: bool,
        filter: &NavQueryFilter,
    ) -> Option<crate::traversal::Binding<DVec3>> {
        let id = saved.id;
        let view = self.view();
        let link = view.link(self.runtime.ids[&id])?;
        let mut anchors = link.points.map(|p| from_h(p) + self.source_to_local);
        let [start, end] = anchors.map(DVec3::as_vec3);
        if !bound
            && !saved.matches(
                start,
                end,
                link.desc.bidirectional,
                link.desc.tag,
                NavAreaId(link.desc.area.index() as u8),
            )
        {
            return None;
        }
        let reverse = start != saved.start && end == saved.start;
        if reverse {
            anchors.reverse();
        }
        let allowed = filter.area_mask.contains(saved.area)
            && link.faces.into_iter().zip(link.points).all(|(key, point)| {
                view.query()
                    .validate_location(
                        hodox::SurfaceLocation3d { key, point },
                        self.runtime.filter(filter),
                    )
                    .is_some()
            });
        Some(crate::traversal::Binding {
            id,
            reverse,
            anchors,
            allowed,
        })
    }
    pub fn pull_funnel(&self, path: &NavPath3d) -> Option<NavPath3d> {
        let surface = self.surface.as_ref()?;
        if !surface.owns_path(path) || !self.runtime.valid_since(&path.corridor, path.sequence) {
            return None;
        }
        NavPath3d::from_output(
            &self.runtime,
            self.runtime.pull(
                &path.corridor,
                #[cfg(feature = "rollback")]
                &path.recipe,
            )?,
            self.source_to_local,
            surface.generation.clone(),
            |id| self.off_mesh_link_revision(id),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OffMeshLinkPolicy::*;
    use hodox::{
        IslandPose3d,
        identity::{IslandId, TileCoord},
        verim::DVec3 as Point,
    };
    const SHIP: IslandId = IslandId(1);
    fn berth(x: f64, yaw: f64) -> IslandPose3d {
        IslandPose3d::new(Point::X * x, yaw).unwrap()
    }
    fn query() -> NavMesh3dQuery {
        let mesh = NavMesh3dAsset::new(
            vec![
                Vec3::ZERO,
                Vec3::X * 4.,
                Vec3::new(4., 0., 4.),
                Vec3::Z * 4.,
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        let mut nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let tile = nav.view().tile(TileCoord(0, 0)).unwrap().clone();
        nav.mount_island(SHIP, berth(5., 0.)).unwrap();
        nav.mount_tile_on_island(SHIP, TileCoord(0, 0), tile)
            .unwrap();
        nav
    }
    #[test]
    fn deck_pose_deadzone_and_dwell_preserve_passengers() {
        let mut nav = query();
        let revision = nav.view().pose_revision();
        assert!(!nav.set_island_pose(SHIP, berth(5.0005, 0.00005)).unwrap());
        assert_eq!(nav.view().pose_revision(), revision);
        let start = Vec3::new(3.5, 0., 1.);
        let end = Vec3::new(5.5, 0., 1.);
        let anchor = LinkAnchor3d::IslandLocal {
            island: SHIP,
            point: Point::new(0.5, 0., 1.),
        };
        let id = nav
            .add_gangplank(
                OffMeshLinkDesc::new(LinkAnchor3d::World(to_h(start.as_dvec3())), anchor),
                GangplankSettings {
                    engage: 2.,
                    release: 2.5,
                    min_dwell_ticks: 2,
                },
            )
            .unwrap();
        nav.update_gangplanks(1, []);
        assert_eq!(nav.off_mesh_link_policy(id), Some(Closed));
        nav.update_gangplanks(2, []);
        assert_eq!(nav.off_mesh_link_policy(id), Some(Open));
        let mut path = nav.find_path(start, end, 0.).unwrap();
        let mut agent = crate::NavAgent3d::default();
        agent.follow_path(path.clone());
        let mid = agent.advance_with_query(&nav, start, 1.);
        let rider = agent.active_off_mesh_link().unwrap();
        assert_eq!(rider.id, id);
        assert!(nav.set_island_pose(SHIP, berth(5.25, 0.)).unwrap());
        nav.update_gangplanks(4, [rider]);
        assert_eq!(nav.off_mesh_link_policy(id), Some(Open));
        assert!(nav.set_island_pose(SHIP, berth(6., 0.)).unwrap());
        nav.update_gangplanks(5, [rider]);
        assert_eq!(nav.off_mesh_link_policy(id), Some(DrainOnly));
        assert!(nav.find_path(start, end + Vec3::X, 0.).is_none());
        nav.update_gangplanks(8, [rider]);
        assert_eq!(nav.off_mesh_link_policy(id), Some(DrainOnly));
        assert_eq!(agent.advance_with_query(&nav, mid, 10.), end + Vec3::X);
        assert!(path.corridor.complete_next_link(nav.runtime.ids[&id]));
        nav.update_gangplanks(9, []);
        assert_eq!(nav.off_mesh_link_policy(id), Some(Closed));
        assert!(
            path.corridor
                .validate(&nav.publications().back().unwrap().2, &nav.view())
        );
        assert_eq!(
            nav.pull_funnel(&path).unwrap().points().last(),
            Some(&(end + Vec3::X))
        );
        nav.unmount_island(SHIP).unwrap();
        assert_eq!(nav.off_mesh_link_policy(id), None);
        assert!(!nav.motions.contains_key(&id));
        assert!(!nav.gangplanks.contains_key(&id));
        assert!(
            !nav.surface
                .as_ref()
                .unwrap()
                .links
                .policies
                .contains_key(&id)
        );
        #[cfg(feature = "rollback")]
        {
            let mut world = nara_ecs::World::new();
            world.insert_resource(nav);
            let bytes = crate::portable::export_3d(&world, &[]).unwrap();
            crate::portable::import_3d(&mut world, &[], &bytes, Default::default()).unwrap();
            assert!(
                world
                    .resource::<NavMesh3dQuery>()
                    .off_mesh_link_ids()
                    .is_empty()
            );
        }
    }
    #[test]
    fn idle_passenger_follows_the_deck_once_per_tick() {
        use nara_scene::spatial::Transform;
        let mut app = nara_app::App::new();
        app.add_plugin(nara_asset::AssetPlugin).unwrap();
        app.add_plugin(crate::Nav3dPlugin).unwrap();
        let nav = query();
        let start = Vec3::new(6., 0., 1.);
        let end = start + Vec3::X * 0.125;
        let mut passenger = crate::NavAgent3d::default()
            .with_motion_mode(crate::MotionMode::Transform)
            .with_speed(5.)
            .with_acceleration(50.);
        passenger.follow_path(nav.find_path(start, end, 0.).unwrap());
        let world = app.world_mut().unwrap();
        world.insert_resource(nav);
        let entity = world
            .spawn((Transform::from_translation(start), passenger))
            .id();
        let step = std::time::Duration::from_millis(100);
        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            end
        );
        for offset in [1., 2., 2.] {
            app.world_mut()
                .unwrap()
                .resource_mut::<NavMesh3dQuery>()
                .set_island_pose(SHIP, berth(5. + offset, 0.))
                .unwrap();
            app.step_fixed(step).unwrap();
            assert_eq!(
                app.world().get::<Transform>(entity).unwrap().translation,
                end + Vec3::X * offset as f32
            );
        }
    }
    #[cfg(feature = "rollback")]
    #[test]
    fn restore_forks_authority_and_replays_ordered_publications() {
        let mut world = nara_ecs::World::new();
        world.insert_resource(query());
        let checkpoint = crate::rollback::NavCheckpoint3d::capture(&world, |_| true);
        let replay = |world: &mut nara_ecs::World| {
            let mut nav = world.resource_mut::<NavMesh3dQuery>();
            nav.begin_tick(42);
            nav.set_island_pose(SHIP, berth(8., 0.)).unwrap();
            nav.set_island_pose(SHIP, berth(8., 1.)).unwrap();
            let log = nav.publications();
            assert!(
                log.iter()
                    .zip(log.iter().skip(1))
                    .all(|(a, b)| a.0 <= b.0 && a.1 + 1 == b.1)
            );
            (nav.runtime.world.digest(), log.clone())
        };
        let first = replay(&mut world);
        let stale = world.resource::<NavMesh3dQuery>().runtime.tx();
        checkpoint.restore(&mut world);
        assert!(
            world
                .resource_mut::<NavMesh3dQuery>()
                .runtime
                .commit(stale)
                .is_err()
        );
        assert_eq!(first, replay(&mut world));
    }

    #[cfg(feature = "rollback")]
    #[test]
    fn restored_stage_has_exactly_one_fresh_decision() {
        let mut world = nara_ecs::World::new();
        let mut nav = query();
        let old = nav.stage_connectivity(false).unwrap();
        world.insert_resource(nav);
        let cp = crate::rollback::NavCheckpoint3d::capture(&world, |_| true);
        for accept in [true, false] {
            cp.restore(&mut world);
            let mut q = world.resource_mut::<NavMesh3dQuery>();
            assert!(q.finalize_connectivity(&old).is_err());
            let token = q.connectivity_token().unwrap();
            if accept {
                q.finalize_connectivity(&token).unwrap();
            } else {
                q.cancel_connectivity(&token).unwrap();
            }
            assert!(q.connectivity_token().is_none());
            let next = q.stage_connectivity(true).unwrap();
            assert!(q.cancel_connectivity(&token).is_err());
            q.cancel_connectivity(&next).unwrap();
        }
    }
    #[cfg(feature = "rollback")]
    #[test]
    fn same_tick_policy_undo_and_gangplank_ordinals_survive_rewind() {
        use crate::rollback::NavCheckpoint3d;
        use nara_input::replay::CanonicalDigest;
        let mut nav = query();
        let mut add = |z| {
            nav.add_gangplank(
                OffMeshLinkDesc::new(
                    LinkAnchor3d::World(Point::new(3.5, 0., z)),
                    LinkAnchor3d::IslandLocal {
                        island: SHIP,
                        point: Point::new(0.5, 0., z),
                    },
                ),
                GangplankSettings {
                    engage: 2.,
                    release: 3.,
                    min_dwell_ticks: 1,
                },
            )
            .unwrap()
        };
        let first = add(1.);
        let second = add(3.);
        nav.update_gangplanks(1, []);
        let mut path = nav
            .find_path(Vec3::new(3.5, 0., 1.), Vec3::new(5.5, 0., 1.), 0.)
            .unwrap();
        let path_digest = |path: &NavPath3d| {
            let mut d = CanonicalDigest::new("gangplank");
            path.write_digest(Some(&nav), None, &mut d).unwrap();
            d.finish()
        };
        let original = path_digest(&path);
        assert_eq!(path.links[0].id, first);
        path.links[0].id = second;
        assert_ne!(original, path_digest(&path));
        nav.begin_tick(2);
        let admission = nav.view().admission_revision();
        assert!(nav.set_off_mesh_link_policy(first, Closed));
        let mut world = nara_ecs::World::new();
        world.insert_resource(nav);
        let cp = NavCheckpoint3d::capture(&world, |_| true);
        let effective_digest = |q: &NavMesh3dQuery| {
            let mut digest = CanonicalDigest::new("undo");
            q.write_digest(&mut digest, &|_| None).unwrap();
            digest.finish()
        };
        let live = world.resource::<NavMesh3dQuery>();
        let mut without_undo = live.clone();
        without_undo.runtime.policy_edit = None;
        assert_ne!(effective_digest(live), effective_digest(&without_undo));
        let reopen = |world: &mut nara_ecs::World| {
            assert!(
                world
                    .resource_mut::<NavMesh3dQuery>()
                    .set_off_mesh_link_policy(first, Open)
            );
            assert_eq!(
                world
                    .resource::<NavMesh3dQuery>()
                    .view()
                    .admission_revision(),
                admission
            );
            let mut d = CanonicalDigest::new("policy");
            NavCheckpoint3d::write_digest(world, |_| None, &mut d).unwrap();
            d.finish()
        };
        {
            let mut q = world.resource_mut::<NavMesh3dQuery>();
            let before = q.clone();
            q.set_off_mesh_link_policy(first, DrainOnly);
            q.set_off_mesh_link_policy(first, Closed);
            assert!(q.checkpoint_eq(&before));
            assert!(q.runtime.policy_edit.is_none());
        }
        cp.restore(&mut world);
        let expected = reopen(&mut world);
        cp.restore(&mut world);
        assert_eq!(reopen(&mut world), expected);
    }

    #[cfg(feature = "rollback")]
    #[test]
    fn recipe_equality_compares_logical_retained_roots() {
        let mut q = query();
        let plan = |q: &NavMesh3dQuery| {
            q.find_path(Vec3::X, Vec3::X * 2., 0.)
                .unwrap()
                .recipe
                .unwrap()
        };
        let saved = plan(&q);
        let independent = plan(&query());
        assert!(!Arc::ptr_eq(&saved.root, &independent.root));
        assert_eq!(saved, independent);
        q.set_island_pose(SHIP, berth(9., 0.)).unwrap();
        let mut changed = saved.clone();
        changed.root = q.runtime.world.capture();
        assert_ne!(saved, changed);
    }
}
