use nara::prelude::*;

use crate::{DemoResult, simulation::TideportSimulation};

pub const RESIDENT_COUNT: usize = 512;
pub const ACTIVE_RESIDENT_COUNT: usize = 256;
pub const TIER_LIVE: u8 = 0;
pub const TIER_ABSTRACTED: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidentState {
    Commuting,
    Evacuating,
    CrossingBridge,
    BoardingTrain,
    Evacuated,
    Stranded,
}

impl ResidentState {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Commuting => 0,
            Self::Evacuating => 1,
            Self::CrossingBridge => 2,
            Self::BoardingTrain => 3,
            Self::Evacuated => 4,
            Self::Stranded => 5,
        }
    }

    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Evacuating,
            2 => Self::CrossingBridge,
            3 => Self::BoardingTrain,
            4 => Self::Evacuated,
            5 => Self::Stranded,
            _ => Self::Commuting,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct BridgeCrossingState {
    pub start: Vec3,
    pub end: Vec3,
    pub progress: f32,
    pub tag: u32,
    pub area: u8,
}

impl BridgeCrossingState {
    // Link IDs belong to the current query, never to a saved resident.
    pub fn on_bridge(self, id: OffMeshLinkId) -> ActiveOffMeshLink3d {
        ActiveOffMeshLink3d {
            id,
            start: self.start,
            end: self.end,
            progress: self.progress,
            tag: self.tag,
            area: NavAreaId(self.area),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct ResidentRecord {
    pub id: u32,
    pub origin: Vec3,
    pub position: Vec3,
    pub destination: Vec3,
    pub home_bank: u8,
    pub state: u8,
    pub tier: u8,
    pub route_progress: f32,
    pub crossing: Option<BridgeCrossingState>,
}

#[derive(Component, Clone, Copy, Debug)]
pub struct ResidentMarker;

#[derive(Resource, Default, Debug)]
pub struct ResidentEntities {
    pub entities: Vec<Option<Entity>>,
}

pub fn initial_residents() -> Vec<ResidentRecord> {
    (0..RESIDENT_COUNT)
        .map(|index| {
            let home_bank = u8::from(index >= ACTIVE_RESIDENT_COUNT);
            let lane = (index % 32) as f32 - 15.5;
            let row = (index / 32) as f32;
            let x = if home_bank == 0 {
                -60.0 + row * 1.35
            } else {
                35.0 + row * 1.35
            };
            let position = Vec3::new(x, 0.0, lane * 1.8);
            let crosses = index % 7 == 0;
            let destination = if crosses {
                Vec3::new(if home_bank == 0 { 58.0 } else { -58.0 }, 0.0, -lane * 1.8)
            } else {
                Vec3::new(
                    x + if home_bank == 0 { 8.0 } else { -8.0 },
                    0.0,
                    -lane * 1.2,
                )
            };
            ResidentRecord {
                id: index as u32,
                origin: position,
                position,
                destination,
                home_bank,
                state: if crosses {
                    ResidentState::CrossingBridge.as_u8()
                } else {
                    ResidentState::Commuting.as_u8()
                },
                tier: if home_bank == 0 {
                    TIER_LIVE
                } else {
                    TIER_ABSTRACTED
                },
                route_progress: 0.0,
                crossing: None,
            }
        })
        .collect()
}

pub fn spawn_initial_live_residents(world: &mut World) -> DemoResult {
    let records = world.resource::<TideportSimulation>().residents.clone();
    let mut entities = vec![None; records.len()];
    for (index, record) in records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.tier == TIER_LIVE)
    {
        entities[index] = Some(spawn_live_resident(world, *record));
    }
    world.resource_mut::<ResidentEntities>().entities = entities;
    Ok(())
}

pub fn spawn_live_resident(world: &mut World, record: ResidentRecord) -> Entity {
    let mut agent = NavAgent3d::autonomous(record.destination);
    let position = match record.crossing {
        Some(crossing) => agent
            .resume_off_mesh_link(
                crossing.on_bridge(world.resource::<TideportSimulation>().bridge.link),
            )
            .expect("crossing validated on capture or restore"),
        None => record.position,
    };
    world
        .spawn((
            Name::new(format!("Resident {:03}", record.id)),
            ResidentMarker,
            Transform3d::from_translation(position),
            agent,
        ))
        .id()
}

/// Merge by roster slot. An unspawned resident keeps its saved span, while a
/// registered agent that landed or was explicitly despawned releases its slot.
pub fn sync_bridge_crossings(world: &mut World) {
    let released = world.resource_scope(|world, mut simulation: Mut<TideportSimulation>| {
        let link = simulation.bridge.link;
        let focus = simulation.lod_focus_bank;
        let entities = &world.resource::<ResidentEntities>().entities;
        let mut released = false;
        for (record, &entity) in simulation.residents.iter_mut().zip(entities) {
            let Some(entity) = entity else { continue };
            let active = world
                .get::<NavAgent3d>(entity)
                .and_then(NavAgent3d::active_off_mesh_link)
                .filter(|span| span.id == link);
            released |= record.crossing.is_some()
                && active.is_none()
                && focus != 2
                && focus != record.home_bank;
            record.crossing = active.map(|span| BridgeCrossingState {
                start: span.start,
                end: span.end,
                progress: span.progress,
                tag: span.tag,
                area: span.area.0,
            });
        }
        released.then_some(focus)
    });
    if let Some(focus) = released {
        apply_focus(world, focus);
    }
}

pub fn reconcile_for_focus(world: &mut World, focus_bank: u8) {
    sync_bridge_crossings(world);
    apply_focus(world, focus_bank);
}

fn apply_focus(world: &mut World, focus_bank: u8) {
    let desired: Vec<(usize, bool, ResidentRecord)> = {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.lod_focus_bank = focus_bank;
        let mut promotions = 0;
        let mut demotions = 0;
        let desired = simulation
            .residents
            .iter_mut()
            .enumerate()
            .filter_map(|(index, record)| {
                let live =
                    record.crossing.is_some() || focus_bank == 2 || record.home_bank == focus_bank;
                let changed = (record.tier == TIER_LIVE) != live;
                if changed {
                    record.tier = if live { TIER_LIVE } else { TIER_ABSTRACTED };
                    if live {
                        promotions += 1;
                    } else {
                        demotions += 1;
                    }
                }
                changed.then_some((index, live, *record))
            })
            .collect();
        simulation.promotions = simulation.promotions.saturating_add(promotions);
        simulation.demotions = simulation.demotions.saturating_add(demotions);
        desired
    };
    for (index, live, record) in desired {
        let entity = world.resource::<ResidentEntities>().entities[index];
        if live {
            let spawned = spawn_live_resident(world, record);
            world.resource_mut::<ResidentEntities>().entities[index] = Some(spawned);
        } else {
            if let Some(entity) = entity {
                let _ = world.despawn(entity);
            }
            world.resource_mut::<ResidentEntities>().entities[index] = None;
        }
    }
}

pub fn live_count(simulation: &TideportSimulation) -> usize {
    simulation
        .residents
        .iter()
        .filter(|record| record.tier == TIER_LIVE)
        .count()
}

pub fn abstracted_count(simulation: &TideportSimulation) -> usize {
    RESIDENT_COUNT - live_count(simulation)
}
