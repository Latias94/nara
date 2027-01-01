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
    pub eligible_at: u64,
}
impl NavMesh3dQuery {
    /// Pin the endpoints to their respective decks. The static island has ID zero.
    pub fn add_gangplank(
        &mut self,
        link: OffMeshLinkDesc<hodox::verim::DVec3>,
        settings: GangplankSettings,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let island = |anchor| match anchor {
            LinkAnchor3d::World(_) => hodox::identity::IslandId(0),
            LinkAnchor3d::IslandLocal { island, .. } => island,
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
        self.runtime
            .insert(id, link, hodox::filter::OffMeshLinkPolicy::Closed)?;
        let mut gate = OffMeshLinkController3d::new(id);
        gate.set_deck_policy(OffMeshLinkPolicy::Closed);
        surface.links.policies.insert(id, OffMeshLinkPolicy::Closed);
        self.gangplanks.insert(
            id,
            Gangplank {
                settings,
                gate,
                eligible_at: self
                    .runtime
                    .history
                    .tick
                    .saturating_add(settings.min_dwell_ticks),
            },
        );
        self.motions.insert(id, Default::default());
        self.sync_deck(id);
        self.revision = Arc::new(());
        Ok(id)
    }
    fn sync_deck(&mut self, id: OffMeshLinkId) {
        let key = self.runtime.ids[&id];
        let view = self.view();
        if view.policy(key).is_none() {
            self.retire_link_indices(id);
            return;
        }
        let motion = self.motions.get_mut(&id).expect("registered crossing");
        let resolved = view.link(key);
        motion.ready = resolved.is_some();
        if let Some(link) = resolved {
            motion.last = Some(link.points.map(from_h));
        }
        self.motion_changed(id);
    }
    // Apply all admission corrections before publishing any host-side index.
    // The caller holds the preceding runtime until both commits succeed.
    pub(super) fn refresh_decks(&mut self) -> Result<(), hodox::TransactionError> {
        let view = self.view();
        let mut tx = self.runtime.tx();
        let mut dirty = false;
        for (&id, plank) in &self.gangplanks {
            let key = self.runtime.ids[&id];
            let Some(policy) = view.policy(key) else {
                continue;
            };
            let effective =
                crate::traversal::effective_policy(plank.gate.policy(), view.link(key).is_some());
            if policy != effective.into() {
                tx.set_link_policy(key, effective.into());
                dirty = true;
            }
        }
        if dirty {
            self.runtime.commit(tx)?;
        }
        for id in self.gangplanks.keys().copied().collect::<Vec<_>>() {
            self.sync_deck(id);
        }
        Ok(())
    }
    /// Number of fixed ticks before the gate may next change policy.
    #[must_use]
    pub fn gangplank_dwell_remaining(&self, id: OffMeshLinkId) -> Option<u64> {
        Some(
            self.gangplanks
                .get(&id)?
                .eligible_at
                .saturating_sub(self.runtime.history.tick),
        )
    }

    /// Restore on the receiving fixed timeline, even if its current policy already matches.
    /// Invalid handles and dwell intervals leave the query unchanged.
    pub fn restore_gangplank(
        &mut self,
        id: OffMeshLinkId,
        policy: OffMeshLinkPolicy,
        remaining: u64,
    ) -> Result<(), NavQueryError> {
        let plank = self
            .gangplanks
            .get(&id)
            .ok_or(NavQueryError::UnmatchedLink)?;
        let deadline = self
            .runtime
            .history
            .tick
            .checked_add(remaining)
            .filter(|_| remaining <= plank.settings.min_dwell_ticks)
            .ok_or(NavQueryError::InvalidDwell)?;
        if !self.set_off_mesh_link_policy(id, policy) {
            return Err(NavQueryError::LinkUnavailable);
        }
        self.gangplanks
            .get_mut(&id)
            .expect("validated gate")
            .eligible_at = deadline;
        Ok(())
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
            if tick < plank.eligible_at {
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
        if !bound && saved.start == saved.end && link.desc.bidirectional {
            return None;
        }
        let reverse = start != saved.start && end == saved.start;
        if reverse {
            anchors.reverse();
        }
        let allowed = filter.area_mask.contains(saved.area)
            && link
                .incident_faces
                .iter()
                .zip(link.points)
                .all(|(keys, point)| {
                    keys.iter().any(|&key| {
                        view.query()
                            .validate_location(
                                hodox::SurfaceLocation3d { key, point },
                                self.runtime.filter(filter),
                            )
                            .is_some()
                    })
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
    fn gangplanks_require_distinct_islands_and_unambiguous_resume_direction() {
        let mut nav = query();
        let settings = GangplankSettings {
            engage: 3.,
            release: 4.,
            min_dwell_ticks: 1,
        };
        let link = |island| {
            OffMeshLinkDesc::new(
                LinkAnchor3d::World(Point::new(3.5, 0., 1.)),
                LinkAnchor3d::IslandLocal {
                    island,
                    point: Point::new(0.5, 0., 1.),
                },
            )
            .bidirectional(true)
        };
        assert_eq!(
            nav.add_gangplank(link(IslandId(0)), settings),
            Err(NavQueryError::InvalidLinkEndpoints)
        );
        let id = nav.add_gangplank(link(SHIP), settings).unwrap();
        let shift = DVec3::X * 134_217_728.;
        nav.set_source_to_local(shift);
        let start = (shift + DVec3::new(3.5, 0., 1.)).as_vec3();
        let saved = crate::ActiveOffMeshLink3d {
            id,
            start,
            end: start,
            progress: 0.5,
            tag: 0,
            area: NavAreaId(0),
        };
        let bound = nav.resolve_crossing(&saved, true, nav.filter()).unwrap();
        assert_eq!(bound.anchors.map(DVec3::as_vec3), [start; 2]);
        assert!(nav.resolve_crossing(&saved, false, nav.filter()).is_none());
    }
    #[test]
    fn first_step_uses_the_live_landing_and_never_chases_a_moved_launch() {
        let mut nav = query();
        let start = Vec3::new(3.5, 0., 1.);
        let end = Vec3::new(5.5, 0., 1.);
        let id = nav
            .add_gangplank(
                OffMeshLinkDesc::new(
                    LinkAnchor3d::World(to_h(start.as_dvec3())),
                    LinkAnchor3d::IslandLocal {
                        island: SHIP,
                        point: Point::new(0.5, 0., 1.),
                    },
                )
                .bidirectional(true),
                GangplankSettings {
                    engage: 2.,
                    release: 3.,
                    min_dwell_ticks: 2,
                },
            )
            .unwrap();
        nav.update_gangplanks(2, []);
        let mut forward = crate::NavAgent3d::default();
        let mut reverse = crate::NavAgent3d::default();
        forward.follow_path(nav.find_path(start, end, 0.).unwrap());
        reverse.follow_path(nav.find_path(end, start, 0.).unwrap());
        nav.set_island_pose(SHIP, berth(5.5, 0.)).unwrap();
        assert_eq!(nav.off_mesh_link_policy(id), Some(Open));
        assert_eq!(
            forward.advance_with_query(&nav, start, 10.),
            end + Vec3::X * 0.5
        );
        assert_eq!(reverse.advance_with_query(&nav, end, 10.), end);
        assert!(reverse.active_off_mesh_link().is_none());
    }

    #[test]
    fn dwell_is_relative_to_the_restoring_clock_for_any_prior_policy() {
        for prior in [Closed, Open] {
            let mut nav = query();
            let id = nav
                .add_gangplank(
                    OffMeshLinkDesc::new(
                        LinkAnchor3d::World(Point::new(3.5, 0., 1.)),
                        LinkAnchor3d::IslandLocal {
                            island: SHIP,
                            point: Point::new(0.5, 0., 1.),
                        },
                    ),
                    GangplankSettings {
                        engage: 2.,
                        release: 3.,
                        min_dwell_ticks: 4,
                    },
                )
                .unwrap();
            nav.set_off_mesh_link_policy(id, prior);
            assert_eq!(
                nav.restore_gangplank(id, Closed, 5),
                Err(NavQueryError::InvalidDwell)
            );
            assert_eq!(nav.off_mesh_link_policy(id), Some(prior));
            nav.restore_gangplank(id, Closed, 2).unwrap();
            nav.update_gangplanks(1, []);
            assert_eq!(nav.off_mesh_link_policy(id), Some(Closed));
            assert_eq!(nav.gangplank_dwell_remaining(id), Some(1));
            nav.update_gangplanks(2, []);
            assert_eq!(nav.off_mesh_link_policy(id), Some(Open));
            assert_eq!(nav.gangplank_dwell_remaining(id), Some(4));
        }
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
    fn suspended_gangplank_recovers_requested_policy_and_retires_all_indices() {
        let mut nav = query();
        let id = nav
            .add_gangplank(
                OffMeshLinkDesc::new(
                    LinkAnchor3d::IslandLocal {
                        island: SHIP,
                        point: Point::new(3.5, 0., 1.),
                    },
                    LinkAnchor3d::World(Point::new(10., 0., 1.)),
                )
                .max_snap_distance(0.1),
                GangplankSettings {
                    engage: 2.,
                    release: 3.,
                    min_dwell_ticks: 1,
                },
            )
            .unwrap();
        assert!(nav.set_off_mesh_link_policy(id, Open));
        assert!(nav.set_off_mesh_link_kind(id, crate::NavTraversalKind::Jump));
        assert_eq!(nav.view().policy(nav.runtime.ids[&id]), Some(Closed.into()));
        #[cfg(feature = "rollback")]
        let (mut nav, id) = {
            let mut world = nara_ecs::World::new();
            world.insert_resource(nav);
            let bytes = crate::portable::export_3d(&world, &[]).unwrap();
            crate::portable::import_3d(&mut world, &[], &bytes, Default::default()).unwrap();
            let nav = world.remove_resource::<NavMesh3dQuery>().unwrap();
            let id = nav.off_mesh_link_ids()[0];
            let mut retired = nav.clone();
            retired.unmount_island(SHIP).unwrap();
            assert!(retired.surface.unwrap().links.unavailable.is_empty());
            (nav, id)
        };
        assert_eq!(nav.off_mesh_link_policy(id), Some(Open));
        let landing = IslandId(2);
        nav.mount_island(landing, berth(9.5, 0.)).unwrap();
        let tile = nav.view().tile(TileCoord(0, 0)).unwrap().clone();
        nav.mount_tile_on_island(landing, TileCoord(0, 0), tile)
            .unwrap();
        assert_eq!(nav.view().policy(nav.runtime.ids[&id]), Some(Open.into()));
        assert!(
            nav.find_path(Vec3::new(8.5, 0., 1.), Vec3::new(10., 0., 1.), 0.01)
                .is_some()
        );
        nav.unmount_island(SHIP).unwrap();
        assert!(nav.surface.unwrap().links.unavailable.is_empty());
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
    fn portable_rejects_retired_unavailable_handles() {
        let mut q = query();
        let stale = OffMeshLinkId::allocate().unwrap();
        q.surface.as_mut().unwrap().links.unavailable.insert(stale);
        let mut w = nara_ecs::World::new();
        w.insert_resource(q);
        let bytes = crate::portable::export_3d(&w, &[]).unwrap();
        w.insert_resource(query());
        assert!(matches!(
            crate::portable::import_3d(&mut w, &[], &bytes, Default::default()),
            Err(crate::portable::PortableNavError::Invalid)
        ));
    }
    #[cfg(feature = "rollback")]
    #[test]
    fn staged_cancel_restores_same_tick_undo_identity_and_digest() {
        let mut q = query();
        let id = q
            .add_gangplank(
                OffMeshLinkDesc::new(
                    LinkAnchor3d::World(Point::new(3.5, 0., 1.)),
                    LinkAnchor3d::IslandLocal {
                        island: SHIP,
                        point: Point::new(0.5, 0., 1.),
                    },
                ),
                GangplankSettings {
                    engage: 2.,
                    release: 3.,
                    min_dwell_ticks: 1,
                },
            )
            .unwrap();
        q.update_gangplanks(1, []);
        q.begin_tick(2);
        let admission = q.view().admission_revision();
        assert!(q.set_off_mesh_link_policy(id, Closed));
        q.stage_connectivity(false).unwrap();
        let digest = |q: &NavMesh3dQuery| {
            let mut d = nara_input::replay::CanonicalDigest::new("staged");
            q.write_digest(&mut d, &|_| None).unwrap();
            d.finish()
        };
        let mut without = q.clone();
        without.runtime.policy_edit = None;
        assert_ne!(digest(&q), digest(&without));
        let mut w = nara_ecs::World::new();
        w.insert_resource(q.clone());
        let bytes = crate::portable::export_3d(&w, &[]).unwrap();
        crate::portable::import_3d(&mut w, &[], &bytes, Default::default()).unwrap();
        let restored = w.remove_resource::<NavMesh3dQuery>().unwrap();
        assert_eq!(digest(&q), digest(&restored));
        let reopen = |mut q: NavMesh3dQuery| {
            q.cancel_connectivity(&q.connectivity_token().unwrap())
                .unwrap();
            assert!(q.set_off_mesh_link_policy(q.off_mesh_link_ids()[0], Open));
            assert_eq!(q.view().admission_revision(), admission);
            digest(&q)
        };
        assert_eq!(reopen(q), reopen(restored));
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
